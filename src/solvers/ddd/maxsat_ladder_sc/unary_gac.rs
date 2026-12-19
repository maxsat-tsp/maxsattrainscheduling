//! Incremental GAC unary totalizer and per-threshold bound propagation for
//! single-model SAT threshold sessions (`reuse-unary-gac`, `reuse-unary-gac-bounds`).
//!
//! Two complementary components live here:
//! 1. [`StaticUnaryTotalizer`]: a fixed-topology balanced binary totalizer over
//!    the aimed visits (at most one per train under `FinalStationArrival`).
//!    Each leaf tracks a unary ladder `c_leaf >= 1, 2, ..., level` lazily as
//!    DDD introduces timepoints, propagating only the delta rectangles `(i, j)`
//!    up to the root. Supports both exact mode (`delta == 1`, replacing the
//!    binary budget entirely when residual capacity <= 512) and coarse mode
//!    (`delta >= 1` adaptive bucket width alongside exact `BinaryObjective`).
//!    Every threshold query `sum <= target` is enforced by a single unit
//!    assumption `!root.lits[target]` so the model remains 100% reusable across
//!    both falling and rising thresholds (`upper`, `bisect`, `close-upper`).
//! 2. [`ThresholdBounds`]: for a given target `T` and disjoint `PairBudget`,
//!    computes valid per-visit lower/upper time bounds `(lb, ub)` and mandatory
//!    cross-train resource orderings via cycle-safe fixed-point propagation.
//!    All derived literals are emitted strictly as per-query assumptions (never
//!    permanent clauses), preserving soundness when subsequent queries raise `T`.

use std::collections::{BTreeSet, HashMap};

use satcoder::{Bool, Lit, SatInstance};
use typed_index_collections::TiVec;

use super::resource_orders::ResourceOrders;
use super::solve::{Occ, VisitId};
use crate::problem::{DelayCostType, Problem};
use crate::solvers::ddd::shared::{pair_budget::PairBudget, precedence};

/// Maximum residual capacity for using [`StaticUnaryTotalizer`] as the exact
/// objective constraint (`delta = 1`) without a parallel `BinaryObjective`.
pub(crate) const EXACT_UNARY_CAPACITY_LIMIT: usize = 512;

/// Target upper cap on unary buckets when operating in coarse GAC cut mode
/// alongside an exact `BinaryObjective` (e.g. `Continuous` on large instances).
pub(crate) const COARSE_UNARY_MAX_BUCKETS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnaryGacMode {
    Off,
    UnaryGac,
    UnaryGacBounds,
    ModuloGac,
    ModuloGacBounds,
    Radix3GacBounds,
}

impl UnaryGacMode {
    pub(crate) fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub(crate) fn uses_threshold_bounds(self) -> bool {
        matches!(
            self,
            Self::UnaryGacBounds | Self::ModuloGacBounds | Self::Radix3GacBounds
        )
    }

    pub(crate) fn uses_modulo(self) -> bool {
        matches!(self, Self::ModuloGac | Self::ModuloGacBounds)
    }

    pub(crate) fn uses_radix3(self) -> bool {
        matches!(self, Self::Radix3GacBounds)
    }
}

/// Choose the smallest bucket width `delta >= 1` such that
/// `residual_capacity / delta <= COARSE_UNARY_MAX_BUCKETS`.
pub(super) fn coarse_bucket_width(residual_capacity: usize) -> usize {
    if residual_capacity <= COARSE_UNARY_MAX_BUCKETS {
        1
    } else {
        residual_capacity.div_ceil(COARSE_UNARY_MAX_BUCKETS)
    }
}

/// Choose the exact radix `M >= 2` for [`StaticModuloTotalizer`]: the smallest
/// integer `m >= 2` such that `m * m >= capacity + 1` (equivalently
/// `max(2, floor(sqrt(capacity)) + 1)`), balancing remainder (`< M`) and
/// quotient (`<= capacity / M < M`) widths at `O(sqrt(capacity))`.
pub(super) fn modulo_base(capacity: usize) -> usize {
    let target = capacity.saturating_add(1);
    let mut lo = 2usize;
    let mut hi = (1usize << (usize::BITS / 2)).min(target.max(2));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if mid.saturating_mul(mid) >= target {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// Choose the exact radix `B >= 2` for [`StaticRadix3Totalizer`]: the smallest
/// integer `b >= 2` such that `b^3 >= capacity + 1`, balancing all three unary
/// digits at `O(capacity^(1/3))` so internal node size drops to `O(capacity^(2/3))`.
pub(super) fn radix3_base(capacity: usize) -> usize {
    let target = capacity.saturating_add(1);
    let mut b = 2usize;
    while b.saturating_mul(b).saturating_mul(b) < target {
        b += 1;
    }
    b
}

struct TotalizerNode<L: Lit> {
    /// `lits[k]` represents `subtree_sum >= k + 1` (0-indexed).
    lits: Vec<Bool<L>>,
    parent: Option<usize>,
    children: Option<(usize, usize)>,
    left_synced: usize,
    right_synced: usize,
}

impl<L: Lit> TotalizerNode<L> {
    fn leaf() -> Self {
        Self {
            lits: Vec::new(),
            parent: None,
            children: None,
            left_synced: 0,
            right_synced: 0,
        }
    }

    fn internal(left: usize, right: usize) -> Self {
        Self {
            lits: Vec::new(),
            parent: None,
            children: Some((left, right)),
            left_synced: 0,
            right_synced: 0,
        }
    }
}

/// Fixed-topology incremental unary totalizer maintaining full GAC with unary
/// monotonicity clauses on every node.
pub(super) struct StaticUnaryTotalizer<L: Lit> {
    capacity: usize,
    nodes: Vec<TotalizerNode<L>>,
    leaf_nodes: Vec<usize>,
    root: Option<usize>,
    clauses_added: usize,
    vars_added: usize,
}

impl<L: Lit + Copy> StaticUnaryTotalizer<L> {
    pub(super) fn new(num_leaves: usize, capacity: usize) -> Self {
        let mut nodes = Vec::with_capacity(num_leaves.saturating_mul(2));
        let mut leaf_nodes = vec![0usize; num_leaves];
        let root = if num_leaves == 0 {
            None
        } else {
            Some(Self::build_subtree(&mut nodes, &mut leaf_nodes, 0, num_leaves))
        };
        Self {
            capacity,
            nodes,
            leaf_nodes,
            root,
            clauses_added: 0,
            vars_added: 0,
        }
    }

    fn build_subtree(
        nodes: &mut Vec<TotalizerNode<L>>,
        leaf_nodes: &mut [usize],
        lo: usize,
        hi: usize,
    ) -> usize {
        debug_assert!(lo < hi);
        if hi - lo == 1 {
            let idx = nodes.len();
            nodes.push(TotalizerNode::leaf());
            leaf_nodes[lo] = idx;
            return idx;
        }
        let mid = lo + (hi - lo) / 2;
        let left = Self::build_subtree(nodes, leaf_nodes, lo, mid);
        let right = Self::build_subtree(nodes, leaf_nodes, mid, hi);
        let idx = nodes.len();
        nodes.push(TotalizerNode::internal(left, right));
        nodes[left].parent = Some(idx);
        nodes[right].parent = Some(idx);
        idx
    }

    /// Record that `trigger => leaf_cost >= level`.
    ///
    /// Safe when levels for the same leaf arrive out of order or repeatedly
    /// (e.g., multiple DDD timepoints falling into the same coarse bucket).
    pub(super) fn add_level(
        &mut self,
        solver: &mut impl SatInstance<L>,
        leaf: usize,
        trigger: Bool<L>,
        level: usize,
    ) {
        if level == 0 || trigger == false.into() {
            return;
        }
        if level > self.capacity {
            solver.add_clause([!trigger]);
            self.clauses_added += 1;
            return;
        }
        let leaf_idx = self.leaf_nodes[leaf];
        let old_len = self.nodes[leaf_idx].lits.len();
        while self.nodes[leaf_idx].lits.len() < level {
            let v = solver.new_var();
            self.vars_added += 1;
            if let Some(&prev) = self.nodes[leaf_idx].lits.last() {
                solver.add_clause([!v, prev]);
                self.clauses_added += 1;
            }
            self.nodes[leaf_idx].lits.push(v);
        }
        let target_lit = self.nodes[leaf_idx].lits[level - 1];
        solver.add_clause([!trigger, target_lit]);
        self.clauses_added += 1;

        if self.nodes[leaf_idx].lits.len() == old_len {
            return;
        }
        let mut cur = self.nodes[leaf_idx].parent;
        while let Some(node_idx) = cur {
            let grew = self.sync_internal(solver, node_idx);
            if !grew {
                break;
            }
            cur = self.nodes[node_idx].parent;
        }
    }

    fn sync_internal(&mut self, solver: &mut impl SatInstance<L>, node_idx: usize) -> bool {
        let (left_idx, right_idx) = self.nodes[node_idx]
            .children
            .expect("sync_internal called on leaf");
        let left_old = self.nodes[node_idx].left_synced;
        let right_old = self.nodes[node_idx].right_synced;
        let left_cur = self.nodes[left_idx].lits.len();
        let right_cur = self.nodes[right_idx].lits.len();
        if left_cur == left_old && right_cur == right_old {
            return false;
        }

        // We track outputs up to `capacity + 1` (indices `0..=capacity`,
        // representing `>= 1` .. `>= capacity + 1`) so `assume_le(capacity)`
        // can negate `root.lits[capacity]`.
        let max_len = self.capacity.saturating_add(1);
        let old_out_len = self.nodes[node_idx].lits.len();
        let new_out_len = left_cur.saturating_add(right_cur).min(max_len);

        while self.nodes[node_idx].lits.len() < new_out_len {
            let v = solver.new_var();
            self.vars_added += 1;
            if let Some(&prev) = self.nodes[node_idx].lits.last() {
                solver.add_clause([!v, prev]);
                self.clauses_added += 1;
            }
            self.nodes[node_idx].lits.push(v);
        }

        // Copy slices to avoid overlapping borrows while mutating solver/counters.
        let mut clauses = 0usize;
        {
            let left_lits = &self.nodes[left_idx].lits;
            let right_lits = &self.nodes[right_idx].lits;
            let out_lits = &self.nodes[node_idx].lits;

            // Left pass-through: left >= i + 1 => out >= i + 1.
            for i in left_old..left_cur.min(max_len) {
                solver.add_clause([!left_lits[i], out_lits[i]]);
                clauses += 1;
            }
            // Right pass-through: right >= j + 1 => out >= j + 1.
            for j in right_old..right_cur.min(max_len) {
                solver.add_clause([!right_lits[j], out_lits[j]]);
                clauses += 1;
            }
            // Cross rectangle 1: new left indices x all current right indices.
            for i in left_old..left_cur {
                for j in 0..right_cur {
                    let out_pos = i + j + 1;
                    if out_pos >= max_len {
                        break;
                    }
                    solver.add_clause([!left_lits[i], !right_lits[j], out_lits[out_pos]]);
                    clauses += 1;
                }
            }
            // Cross rectangle 2: old left indices x new right indices.
            for j in right_old..right_cur {
                for i in 0..left_old {
                    let out_pos = i + j + 1;
                    if out_pos >= max_len {
                        break;
                    }
                    solver.add_clause([!left_lits[i], !right_lits[j], out_lits[out_pos]]);
                    clauses += 1;
                }
            }
        }

        self.clauses_added += clauses;
        self.nodes[node_idx].left_synced = left_cur;
        self.nodes[node_idx].right_synced = right_cur;
        self.nodes[node_idx].lits.len() > old_out_len
    }

    /// Return the single assumption literal enforcing `sum <= target`, or `None`
    /// if the current leaf domains already guarantee `sum <= target`.
    pub(super) fn assume_le(&self, target: usize) -> Option<Bool<L>> {
        debug_assert!(target <= self.capacity);
        let root_idx = self.root?;
        self.nodes[root_idx].lits.get(target).map(|&lit| !lit)
    }

    pub(super) fn clauses_added(&self) -> usize {
        self.clauses_added
    }

    pub(super) fn vars_added(&self) -> usize {
        self.vars_added
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.capacity
    }
}

struct ModuloNode<L: Lit> {
    /// `q_lits[k]` represents `subtree_q >= k + 1` (0-indexed).
    q_lits: Vec<Bool<L>>,
    /// `r_lits[k]` represents `subtree_r >= k + 1` (0-indexed, len <= modulus - 1).
    r_lits: Vec<Bool<L>>,
    /// Intermediate `q_L + q_R` sum before adding `carry` (internal nodes only).
    q_sum_lits: Vec<Bool<L>>,
    /// Single carry bit `r_L + r_R >= modulus` (allocated lazily on first sync).
    carry: Option<Bool<L>>,
    carry_base_linked: bool,
    q_sum_linked: usize,
    parent: Option<usize>,
    children: Option<(usize, usize)>,
    q_left_synced: usize,
    q_right_synced: usize,
    r_left_synced: usize,
    r_right_synced: usize,
}

impl<L: Lit> ModuloNode<L> {
    fn leaf() -> Self {
        Self {
            q_lits: Vec::new(),
            r_lits: Vec::new(),
            q_sum_lits: Vec::new(),
            carry: None,
            carry_base_linked: false,
            q_sum_linked: 0,
            parent: None,
            children: None,
            q_left_synced: 0,
            q_right_synced: 0,
            r_left_synced: 0,
            r_right_synced: 0,
        }
    }

    fn internal(left: usize, right: usize) -> Self {
        Self {
            q_lits: Vec::new(),
            r_lits: Vec::new(),
            q_sum_lits: Vec::new(),
            carry: None,
            carry_base_linked: false,
            q_sum_linked: 0,
            parent: None,
            children: Some((left, right)),
            q_left_synced: 0,
            q_right_synced: 0,
            r_left_synced: 0,
            r_right_synced: 0,
        }
    }
}

/// Exact fixed-topology incremental Modulo Totalizer (radix `M = modulo_base(C)`).
///
/// Represents every subtree sum `S = q * M + r` (`0 <= r < M`) in unary digits
/// `q` and `r` with zero rounding slack across the entire range `[0, capacity]`.
/// Each leaf timepoint `x` of residual cost `c = q * M + r` connects via at most
/// two order-independent clauses (`[!x, Q[q-1]]` and `[!x, Q[q], R[r-1]]`),
/// preserving exactness even as DDD inserts timepoints out of order.
pub(super) struct StaticModuloTotalizer<L: Lit> {
    capacity: usize,
    modulus: usize,
    max_q_len: usize,
    nodes: Vec<ModuloNode<L>>,
    leaf_nodes: Vec<usize>,
    root: Option<usize>,
    target_guards: HashMap<(Bool<L>, Bool<L>), Bool<L>>,
    clauses_added: usize,
    vars_added: usize,
}

impl<L: Lit + Copy + Eq + std::hash::Hash> StaticModuloTotalizer<L> {
    pub(super) fn new(num_leaves: usize, capacity: usize, modulus: usize) -> Self {
        assert!(modulus >= 2, "modulo totalizer requires modulus >= 2");
        let mut nodes = Vec::with_capacity(num_leaves.saturating_mul(2));
        let mut leaf_nodes = vec![0usize; num_leaves];
        let root = if num_leaves == 0 {
            None
        } else {
            Some(Self::build_subtree(&mut nodes, &mut leaf_nodes, 0, num_leaves))
        };
        let max_q_len = (capacity / modulus).saturating_add(1);
        Self {
            capacity,
            modulus,
            max_q_len,
            nodes,
            leaf_nodes,
            root,
            target_guards: HashMap::new(),
            clauses_added: 0,
            vars_added: 0,
        }
    }

    fn build_subtree(
        nodes: &mut Vec<ModuloNode<L>>,
        leaf_nodes: &mut [usize],
        lo: usize,
        hi: usize,
    ) -> usize {
        debug_assert!(lo < hi);
        if hi - lo == 1 {
            let idx = nodes.len();
            nodes.push(ModuloNode::leaf());
            leaf_nodes[lo] = idx;
            return idx;
        }
        let mid = lo + (hi - lo) / 2;
        let left = Self::build_subtree(nodes, leaf_nodes, lo, mid);
        let right = Self::build_subtree(nodes, leaf_nodes, mid, hi);
        let idx = nodes.len();
        nodes.push(ModuloNode::internal(left, right));
        nodes[left].parent = Some(idx);
        nodes[right].parent = Some(idx);
        idx
    }

    fn extend_unary(
        solver: &mut impl SatInstance<L>,
        lits: &mut Vec<Bool<L>>,
        target_len: usize,
        vars_added: &mut usize,
        clauses_added: &mut usize,
    ) {
        while lits.len() < target_len {
            let v = solver.new_var();
            *vars_added += 1;
            if let Some(&prev) = lits.last() {
                solver.add_clause([!v, prev]);
                *clauses_added += 1;
            }
            lits.push(v);
        }
    }

    /// Record exact lower bound `trigger => leaf_cost >= level`.
    pub(super) fn add_level(
        &mut self,
        solver: &mut impl SatInstance<L>,
        leaf: usize,
        trigger: Bool<L>,
        level: usize,
    ) {
        if level == 0 || trigger == false.into() {
            return;
        }
        if level > self.capacity {
            solver.add_clause([!trigger]);
            self.clauses_added += 1;
            return;
        }
        let m = self.modulus;
        let q = level / m;
        let r = level % m;
        let leaf_idx = self.leaf_nodes[leaf];
        let old_q_len = self.nodes[leaf_idx].q_lits.len();
        let old_r_len = self.nodes[leaf_idx].r_lits.len();

        let next_q_possible = q.saturating_add(1).saturating_mul(m) <= self.capacity;
        let needed_q = if r > 0 && next_q_possible {
            q + 1
        } else {
            q
        };
        Self::extend_unary(
            solver,
            &mut self.nodes[leaf_idx].q_lits,
            needed_q.min(self.max_q_len),
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        if r > 0 {
            Self::extend_unary(
                solver,
                &mut self.nodes[leaf_idx].r_lits,
                r,
                &mut self.vars_added,
                &mut self.clauses_added,
            );
        }

        if q > 0 {
            let q_lit = self.nodes[leaf_idx].q_lits[q - 1];
            solver.add_clause([!trigger, q_lit]);
            self.clauses_added += 1;
        }
        if r > 0 {
            let r_lit = self.nodes[leaf_idx].r_lits[r - 1];
            if next_q_possible {
                let q_next = self.nodes[leaf_idx].q_lits[q];
                solver.add_clause([!trigger, q_next, r_lit]);
            } else {
                // Any higher quotient `(q + 1) * M` exceeds session capacity.
                solver.add_clause([!trigger, r_lit]);
            }
            self.clauses_added += 1;
        }

        if self.nodes[leaf_idx].q_lits.len() == old_q_len
            && self.nodes[leaf_idx].r_lits.len() == old_r_len
        {
            return;
        }

        let mut cur = self.nodes[leaf_idx].parent;
        while let Some(node_idx) = cur {
            let grew = self.sync_internal(solver, node_idx);
            if !grew {
                break;
            }
            cur = self.nodes[node_idx].parent;
        }
    }

    fn sync_internal(&mut self, solver: &mut impl SatInstance<L>, node_idx: usize) -> bool {
        let (left_idx, right_idx) = self.nodes[node_idx]
            .children
            .expect("sync_internal called on leaf");
        let q_left_old = self.nodes[node_idx].q_left_synced;
        let q_right_old = self.nodes[node_idx].q_right_synced;
        let r_left_old = self.nodes[node_idx].r_left_synced;
        let r_right_old = self.nodes[node_idx].r_right_synced;

        let q_left_cur = self.nodes[left_idx].q_lits.len();
        let q_right_cur = self.nodes[right_idx].q_lits.len();
        let r_left_cur = self.nodes[left_idx].r_lits.len();
        let r_right_cur = self.nodes[right_idx].r_lits.len();

        if q_left_cur == q_left_old
            && q_right_cur == q_right_old
            && r_left_cur == r_left_old
            && r_right_cur == r_right_old
        {
            return false;
        }

        let m = self.modulus;
        let max_q_len = self.max_q_len;
        let old_q_out_len = self.nodes[node_idx].q_lits.len();
        let old_r_out_len = self.nodes[node_idx].r_lits.len();

        // Allocate the single carry bit for this internal node on first use.
        let carry = match self.nodes[node_idx].carry {
            Some(c) => c,
            None => {
                let c = solver.new_var();
                self.vars_added += 1;
                self.nodes[node_idx].carry = Some(c);
                c
            }
        };

        // 1. Remainder merge: r_L + r_R (mod M) -> (r_out, carry).
        let new_r_len = r_left_cur.saturating_add(r_right_cur).min(m - 1);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].r_lits,
            new_r_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );

        let mut clauses = 0usize;
        if r_left_cur > r_left_old || r_right_cur > r_right_old {
            let r_left = &self.nodes[left_idx].r_lits;
            let r_right = &self.nodes[right_idx].r_lits;
            let r_out = &self.nodes[node_idx].r_lits;

            for i in r_left_old..r_left_cur {
                solver.add_clause([!r_left[i], carry, r_out[i]]);
                clauses += 1;
            }
            for j in r_right_old..r_right_cur {
                solver.add_clause([!r_right[j], carry, r_out[j]]);
                clauses += 1;
            }
            // Rectangle 1: new left remainder indices x all current right remainder indices.
            for i in r_left_old..r_left_cur {
                for j in 0..r_right_cur {
                    let sum = i + j + 2;
                    if sum < m {
                        solver.add_clause([!r_left[i], !r_right[j], carry, r_out[sum - 1]]);
                        clauses += 1;
                    } else if sum == m {
                        solver.add_clause([!r_left[i], !r_right[j], carry]);
                        clauses += 1;
                    } else {
                        solver.add_clause([!r_left[i], !r_right[j], r_out[sum - m - 1]]);
                        clauses += 1;
                    }
                }
            }
            // Rectangle 2: old left remainder indices x new right remainder indices.
            for j in r_right_old..r_right_cur {
                for i in 0..r_left_old {
                    let sum = i + j + 2;
                    if sum < m {
                        solver.add_clause([!r_left[i], !r_right[j], carry, r_out[sum - 1]]);
                        clauses += 1;
                    } else if sum == m {
                        solver.add_clause([!r_left[i], !r_right[j], carry]);
                        clauses += 1;
                    } else {
                        solver.add_clause([!r_left[i], !r_right[j], r_out[sum - m - 1]]);
                        clauses += 1;
                    }
                }
            }
        }

        // 2a. Intermediate quotient sum: q_L + q_R -> q_sum_lits (capped at max_q_len).
        let new_q_sum_len = q_left_cur.saturating_add(q_right_cur).min(max_q_len);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].q_sum_lits,
            new_q_sum_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );

        if q_left_cur > q_left_old || q_right_cur > q_right_old {
            let q_left = &self.nodes[left_idx].q_lits;
            let q_right = &self.nodes[right_idx].q_lits;
            let q_sum = &self.nodes[node_idx].q_sum_lits;

            for i in q_left_old..q_left_cur.min(max_q_len) {
                solver.add_clause([!q_left[i], q_sum[i]]);
                clauses += 1;
            }
            for j in q_right_old..q_right_cur.min(max_q_len) {
                solver.add_clause([!q_right[j], q_sum[j]]);
                clauses += 1;
            }
            for i in q_left_old..q_left_cur {
                for j in 0..q_right_cur {
                    let pos = i + j + 1;
                    if pos >= max_q_len {
                        break;
                    }
                    solver.add_clause([!q_left[i], !q_right[j], q_sum[pos]]);
                    clauses += 1;
                }
            }
            for j in q_right_old..q_right_cur {
                for i in 0..q_left_old {
                    let pos = i + j + 1;
                    if pos >= max_q_len {
                        break;
                    }
                    solver.add_clause([!q_left[i], !q_right[j], q_sum[pos]]);
                    clauses += 1;
                }
            }
        }

        // 2b. Add 1-bit carry: q_out = q_sum + carry (capped at max_q_len).
        let q_sum_cur = self.nodes[node_idx].q_sum_lits.len();
        let new_q_out_len = q_sum_cur.saturating_add(1).min(max_q_len);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].q_lits,
            new_q_out_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );

        if !self.nodes[node_idx].carry_base_linked && !self.nodes[node_idx].q_lits.is_empty() {
            let q0 = self.nodes[node_idx].q_lits[0];
            solver.add_clause([!carry, q0]);
            clauses += 1;
            self.nodes[node_idx].carry_base_linked = true;
        }
        let q_sum_old = self.nodes[node_idx].q_sum_linked;
        if q_sum_cur > q_sum_old {
            let q_sum = &self.nodes[node_idx].q_sum_lits;
            let q_out = &self.nodes[node_idx].q_lits;
            for k in q_sum_old..q_sum_cur {
                solver.add_clause([!q_sum[k], q_out[k]]);
                clauses += 1;
                if k + 1 < max_q_len {
                    solver.add_clause([!q_sum[k], !carry, q_out[k + 1]]);
                    clauses += 1;
                }
            }
            self.nodes[node_idx].q_sum_linked = q_sum_cur;
        }

        self.clauses_added += clauses;
        self.nodes[node_idx].q_left_synced = q_left_cur;
        self.nodes[node_idx].q_right_synced = q_right_cur;
        self.nodes[node_idx].r_left_synced = r_left_cur;
        self.nodes[node_idx].r_right_synced = r_right_cur;

        self.nodes[node_idx].q_lits.len() > old_q_out_len
            || self.nodes[node_idx].r_lits.len() > old_r_out_len
    }

    /// Return exact per-query assumptions enforcing `sum <= target` (`target <= capacity`).
    /// All conditional clauses are guarded by cached selector literals so raising
    /// `target` in subsequent queries leaves previous guards inactive.
    pub(super) fn assume_le(
        &mut self,
        solver: &mut impl SatInstance<L>,
        target: usize,
    ) -> Vec<Bool<L>> {
        debug_assert!(target <= self.capacity);
        let mut out = Vec::with_capacity(2);
        let Some(root_idx) = self.root else {
            return out;
        };
        let q_t = target / self.modulus;
        let r_t = target % self.modulus;

        if let Some(&q_over) = self.nodes[root_idx].q_lits.get(q_t) {
            out.push(!q_over);
        }
        if r_t < self.modulus - 1 {
            if let Some(&r_over) = self.nodes[root_idx].r_lits.get(r_t) {
                if q_t == 0 {
                    out.push(!r_over);
                } else if let Some(&q_eq) = self.nodes[root_idx].q_lits.get(q_t - 1) {
                    let sel = *self
                        .target_guards
                        .entry((q_eq, r_over))
                        .or_insert_with(|| {
                            let v = solver.new_var();
                            self.vars_added += 1;
                            solver.add_clause([!v, !q_eq, !r_over]);
                            self.clauses_added += 1;
                            v
                        });
                    out.push(sel);
                }
            }
        }
        out
    }

    pub(super) fn clauses_added(&self) -> usize {
        self.clauses_added
    }

    pub(super) fn vars_added(&self) -> usize {
        self.vars_added
    }

    #[cfg(test)]
    pub(super) fn modulus(&self) -> usize {
        self.modulus
    }
}

struct Radix3Node<L: Lit> {
    /// Low digit `d0 in 0..B` (`d0[k]` <=> `d0 >= k + 1`, len <= B - 1).
    d0: Vec<Bool<L>>,
    /// Middle digit `d1 in 0..B` (`d1[k]` <=> `d1 >= k + 1`, len <= B - 1).
    d1: Vec<Bool<L>>,
    /// High digit `d2 in 0..=C/B^2` (`d2[k]` <=> `d2 >= k + 1`, len <= max_d2_len).
    d2: Vec<Bool<L>>,
    /// Intermediate `d1_L + d1_R (mod B)` before adding `c0` (internal only).
    s1: Vec<Bool<L>>,
    /// Intermediate `d2_L + d2_R` before adding `c1` (internal only).
    s2: Vec<Bool<L>>,
    /// Carry bits for internal node: `c0` (d0_L + d0_R >= B), `c1a` (d1_L + d1_R >= B),
    /// `wrap1` (s1 == B-1 && c0), and `c1` (c1a || wrap1).
    c0: Option<Bool<L>>,
    c1a: Option<Bool<L>>,
    wrap1: Option<Bool<L>>,
    c1: Option<Bool<L>>,
    stage2b_base_linked: bool,
    stage2b_wrap_linked: bool,
    s1_linked: usize,
    c1_base_linked: bool,
    s2_linked: usize,
    parent: Option<usize>,
    children: Option<(usize, usize)>,
    d0_left_synced: usize,
    d0_right_synced: usize,
    d1_left_synced: usize,
    d1_right_synced: usize,
    d2_left_synced: usize,
    d2_right_synced: usize,
}

impl<L: Lit> Radix3Node<L> {
    fn leaf() -> Self {
        Self {
            d0: Vec::new(),
            d1: Vec::new(),
            d2: Vec::new(),
            s1: Vec::new(),
            s2: Vec::new(),
            c0: None,
            c1a: None,
            wrap1: None,
            c1: None,
            stage2b_base_linked: false,
            stage2b_wrap_linked: false,
            s1_linked: 0,
            c1_base_linked: false,
            s2_linked: 0,
            parent: None,
            children: None,
            d0_left_synced: 0,
            d0_right_synced: 0,
            d1_left_synced: 0,
            d1_right_synced: 0,
            d2_left_synced: 0,
            d2_right_synced: 0,
        }
    }

    fn internal(left: usize, right: usize) -> Self {
        let mut node = Self::leaf();
        node.children = Some((left, right));
        node
    }
}

/// Exact fixed-topology incremental 3-digit Mixed-Radix Totalizer (radix `B = radix3_base(C)`).
///
/// Represents every subtree sum `S = d2 * B^2 + d1 * B + d0` (`0 <= d0, d1 < B`)
/// with zero rounding slack and `O(B^2) = O(C^(2/3))` clauses per internal node
/// (~10x fewer clauses than 2-digit modulo on `C ~ 24,000`).
pub(super) struct StaticRadix3Totalizer<L: Lit> {
    capacity: usize,
    base: usize,
    base_sq: usize,
    max_d2_len: usize,
    nodes: Vec<Radix3Node<L>>,
    leaf_nodes: Vec<usize>,
    root: Option<usize>,
    guard2: HashMap<(Bool<L>, Bool<L>), Bool<L>>,
    guard3: HashMap<(Bool<L>, Bool<L>, Bool<L>), Bool<L>>,
    clauses_added: usize,
    vars_added: usize,
}

impl<L: Lit + Copy + Eq + std::hash::Hash> StaticRadix3Totalizer<L> {
    pub(super) fn new(num_leaves: usize, capacity: usize, base: usize) -> Self {
        assert!(base >= 2, "radix3 totalizer requires base >= 2");
        let base_sq = base.saturating_mul(base);
        let mut nodes = Vec::with_capacity(num_leaves.saturating_mul(2));
        let mut leaf_nodes = vec![0usize; num_leaves];
        let root = if num_leaves == 0 {
            None
        } else {
            Some(Self::build_subtree(&mut nodes, &mut leaf_nodes, 0, num_leaves))
        };
        let max_d2_len = (capacity / base_sq).saturating_add(1);
        Self {
            capacity,
            base,
            base_sq,
            max_d2_len,
            nodes,
            leaf_nodes,
            root,
            guard2: HashMap::new(),
            guard3: HashMap::new(),
            clauses_added: 0,
            vars_added: 0,
        }
    }

    fn build_subtree(
        nodes: &mut Vec<Radix3Node<L>>,
        leaf_nodes: &mut [usize],
        lo: usize,
        hi: usize,
    ) -> usize {
        debug_assert!(lo < hi);
        if hi - lo == 1 {
            let idx = nodes.len();
            nodes.push(Radix3Node::leaf());
            leaf_nodes[lo] = idx;
            return idx;
        }
        let mid = lo + (hi - lo) / 2;
        let left = Self::build_subtree(nodes, leaf_nodes, lo, mid);
        let right = Self::build_subtree(nodes, leaf_nodes, mid, hi);
        let idx = nodes.len();
        nodes.push(Radix3Node::internal(left, right));
        nodes[left].parent = Some(idx);
        nodes[right].parent = Some(idx);
        idx
    }

    fn extend_unary(
        solver: &mut impl SatInstance<L>,
        lits: &mut Vec<Bool<L>>,
        target_len: usize,
        vars_added: &mut usize,
        clauses_added: &mut usize,
    ) {
        while lits.len() < target_len {
            let v = solver.new_var();
            *vars_added += 1;
            if let Some(&prev) = lits.last() {
                solver.add_clause([!v, prev]);
                *clauses_added += 1;
            }
            lits.push(v);
        }
    }

    /// Record exact lower bound `trigger => leaf_cost >= level`.
    pub(super) fn add_level(
        &mut self,
        solver: &mut impl SatInstance<L>,
        leaf: usize,
        trigger: Bool<L>,
        level: usize,
    ) {
        if level == 0 || trigger == false.into() {
            return;
        }
        if level > self.capacity {
            solver.add_clause([!trigger]);
            self.clauses_added += 1;
            return;
        }
        let b = self.base;
        let b2 = self.base_sq;
        let d2 = level / b2;
        let rem = level % b2;
        let d1 = rem / b;
        let d0 = rem % b;

        let leaf_idx = self.leaf_nodes[leaf];
        let old_d0 = self.nodes[leaf_idx].d0.len();
        let old_d1 = self.nodes[leaf_idx].d1.len();
        let old_d2 = self.nodes[leaf_idx].d2.len();

        let next_d2_possible = d2.saturating_add(1).saturating_mul(b2) <= self.capacity;
        let next_d1_possible = (d1 + 1 < b)
            && d2
                .saturating_mul(b2)
                .saturating_add((d1 + 1).saturating_mul(b))
                <= self.capacity;

        let needed_d2 = if (d1 > 0 || d0 > 0) && next_d2_possible {
            d2 + 1
        } else {
            d2
        };
        let needed_d1 = if d0 > 0 && next_d1_possible {
            d1 + 1
        } else {
            d1
        };

        Self::extend_unary(
            solver,
            &mut self.nodes[leaf_idx].d2,
            needed_d2.min(self.max_d2_len),
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        Self::extend_unary(
            solver,
            &mut self.nodes[leaf_idx].d1,
            needed_d1.min(b - 1),
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        if d0 > 0 {
            Self::extend_unary(
                solver,
                &mut self.nodes[leaf_idx].d0,
                d0,
                &mut self.vars_added,
                &mut self.clauses_added,
            );
        }

        if d2 > 0 {
            let lit = self.nodes[leaf_idx].d2[d2 - 1];
            solver.add_clause([!trigger, lit]);
            self.clauses_added += 1;
        }
        if d1 > 0 {
            let d1_lit = self.nodes[leaf_idx].d1[d1 - 1];
            if next_d2_possible {
                let d2_next = self.nodes[leaf_idx].d2[d2];
                solver.add_clause([!trigger, d2_next, d1_lit]);
            } else {
                solver.add_clause([!trigger, d1_lit]);
            }
            self.clauses_added += 1;
        }
        if d0 > 0 {
            let mut clause = Vec::with_capacity(4);
            clause.push(!trigger);
            if next_d2_possible {
                clause.push(self.nodes[leaf_idx].d2[d2]);
            }
            if next_d1_possible {
                clause.push(self.nodes[leaf_idx].d1[d1]);
            }
            clause.push(self.nodes[leaf_idx].d0[d0 - 1]);
            solver.add_clause(clause);
            self.clauses_added += 1;
        }

        if self.nodes[leaf_idx].d0.len() == old_d0
            && self.nodes[leaf_idx].d1.len() == old_d1
            && self.nodes[leaf_idx].d2.len() == old_d2
        {
            return;
        }

        let mut cur = self.nodes[leaf_idx].parent;
        while let Some(node_idx) = cur {
            let grew = self.sync_internal(solver, node_idx);
            if !grew {
                break;
            }
            cur = self.nodes[node_idx].parent;
        }
    }

    fn emit_mod_delta(
        solver: &mut impl SatInstance<L>,
        left: &[Bool<L>],
        right: &[Bool<L>],
        out: &[Bool<L>],
        carry: Bool<L>,
        left_old: usize,
        right_old: usize,
        base: usize,
    ) -> usize {
        let left_cur = left.len();
        let right_cur = right.len();
        let mut clauses = 0usize;
        if left_cur == left_old && right_cur == right_old {
            return 0;
        }
        for i in left_old..left_cur {
            solver.add_clause([!left[i], carry, out[i]]);
            clauses += 1;
        }
        for j in right_old..right_cur {
            solver.add_clause([!right[j], carry, out[j]]);
            clauses += 1;
        }
        for i in left_old..left_cur {
            for j in 0..right_cur {
                let sum = i + j + 2;
                if sum < base {
                    solver.add_clause([!left[i], !right[j], carry, out[sum - 1]]);
                    clauses += 1;
                } else if sum == base {
                    solver.add_clause([!left[i], !right[j], carry]);
                    clauses += 1;
                } else {
                    solver.add_clause([!left[i], !right[j], out[sum - base - 1]]);
                    clauses += 1;
                }
            }
        }
        for j in right_old..right_cur {
            for i in 0..left_old {
                let sum = i + j + 2;
                if sum < base {
                    solver.add_clause([!left[i], !right[j], carry, out[sum - 1]]);
                    clauses += 1;
                } else if sum == base {
                    solver.add_clause([!left[i], !right[j], carry]);
                    clauses += 1;
                } else {
                    solver.add_clause([!left[i], !right[j], out[sum - base - 1]]);
                    clauses += 1;
                }
            }
        }
        clauses
    }

    fn sync_internal(&mut self, solver: &mut impl SatInstance<L>, node_idx: usize) -> bool {
        let (left_idx, right_idx) = self.nodes[node_idx]
            .children
            .expect("sync_internal called on leaf");

        let d0_l_old = self.nodes[node_idx].d0_left_synced;
        let d0_r_old = self.nodes[node_idx].d0_right_synced;
        let d1_l_old = self.nodes[node_idx].d1_left_synced;
        let d1_r_old = self.nodes[node_idx].d1_right_synced;
        let d2_l_old = self.nodes[node_idx].d2_left_synced;
        let d2_r_old = self.nodes[node_idx].d2_right_synced;

        let d0_l_cur = self.nodes[left_idx].d0.len();
        let d0_r_cur = self.nodes[right_idx].d0.len();
        let d1_l_cur = self.nodes[left_idx].d1.len();
        let d1_r_cur = self.nodes[right_idx].d1.len();
        let d2_l_cur = self.nodes[left_idx].d2.len();
        let d2_r_cur = self.nodes[right_idx].d2.len();

        if d0_l_cur == d0_l_old
            && d0_r_cur == d0_r_old
            && d1_l_cur == d1_l_old
            && d1_r_cur == d1_r_old
            && d2_l_cur == d2_l_old
            && d2_r_cur == d2_r_old
        {
            return false;
        }

        let b = self.base;
        let max_d2_len = self.max_d2_len;
        let old_d0_out = self.nodes[node_idx].d0.len();
        let old_d1_out = self.nodes[node_idx].d1.len();
        let old_d2_out = self.nodes[node_idx].d2.len();

        // Allocate the 4 internal carry variables on first sync.
        let (c0, c1a, wrap1, c1) = if let (Some(c0), Some(c1a), Some(w1), Some(c1)) = (
            self.nodes[node_idx].c0,
            self.nodes[node_idx].c1a,
            self.nodes[node_idx].wrap1,
            self.nodes[node_idx].c1,
        ) {
            (c0, c1a, w1, c1)
        } else {
            let c0 = solver.new_var();
            let c1a = solver.new_var();
            let w1 = solver.new_var();
            let c1 = solver.new_var();
            self.vars_added += 4;
            self.nodes[node_idx].c0 = Some(c0);
            self.nodes[node_idx].c1a = Some(c1a);
            self.nodes[node_idx].wrap1 = Some(w1);
            self.nodes[node_idx].c1 = Some(c1);
            // Carry consolidation + mutual exclusion between c1a and wrap1:
            // d1_L + d1_R >= B implies s1 <= B-2, so wrap1 (s1 == B-1 && c0) cannot co-occur.
            solver.add_clause([!c1a, c1]);
            solver.add_clause([!w1, c1]);
            solver.add_clause([!c1a, !w1]);
            self.clauses_added += 3;
            (c0, c1a, w1, c1)
        };

        let mut clauses = 0usize;

        // 1. Digit 0 merge: d0_L + d0_R (mod B) -> (d0_out, c0).
        let new_d0_len = d0_l_cur.saturating_add(d0_r_cur).min(b - 1);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].d0,
            new_d0_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        clauses += Self::emit_mod_delta(
            solver,
            &self.nodes[left_idx].d0,
            &self.nodes[right_idx].d0,
            &self.nodes[node_idx].d0,
            c0,
            d0_l_old,
            d0_r_old,
            b,
        );

        // 2a. Digit 1 merge: d1_L + d1_R (mod B) -> (s1, c1a).
        let new_s1_len = d1_l_cur.saturating_add(d1_r_cur).min(b - 1);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].s1,
            new_s1_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        clauses += Self::emit_mod_delta(
            solver,
            &self.nodes[left_idx].d1,
            &self.nodes[right_idx].d1,
            &self.nodes[node_idx].s1,
            c1a,
            d1_l_old,
            d1_r_old,
            b,
        );

        // 2b. Add 1-bit carry `c0` to `(s1, c1a)` (mod B) -> `(d1_out, wrap1 -> c1)`.
        let s1_cur = self.nodes[node_idx].s1.len();
        let new_d1_len = s1_cur.saturating_add(1).min(b - 1);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].d1,
            new_d1_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        if !self.nodes[node_idx].stage2b_base_linked && !self.nodes[node_idx].d1.is_empty() {
            let d1_0 = self.nodes[node_idx].d1[0];
            solver.add_clause([!c0, wrap1, d1_0]);
            clauses += 1;
            self.nodes[node_idx].stage2b_base_linked = true;
        }
        if !self.nodes[node_idx].stage2b_wrap_linked && s1_cur == b - 1 {
            let s1_top = self.nodes[node_idx].s1[b - 2];
            solver.add_clause([!s1_top, !c0, wrap1]);
            clauses += 1;
            self.nodes[node_idx].stage2b_wrap_linked = true;
        }
        let s1_old = self.nodes[node_idx].s1_linked;
        if s1_cur > s1_old {
            let s1 = &self.nodes[node_idx].s1;
            let d1_out = &self.nodes[node_idx].d1;
            for k in s1_old..s1_cur {
                solver.add_clause([!s1[k], wrap1, d1_out[k]]);
                clauses += 1;
                if k + 1 < b - 1 {
                    solver.add_clause([!s1[k], !c0, wrap1, d1_out[k + 1]]);
                    clauses += 1;
                }
            }
            self.nodes[node_idx].s1_linked = s1_cur;
        }

        // 3a. High digit merge: d2_L + d2_R -> s2 (capped at max_d2_len).
        let new_s2_len = d2_l_cur.saturating_add(d2_r_cur).min(max_d2_len);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].s2,
            new_s2_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        if d2_l_cur > d2_l_old || d2_r_cur > d2_r_old {
            let d2_l = &self.nodes[left_idx].d2;
            let d2_r = &self.nodes[right_idx].d2;
            let s2 = &self.nodes[node_idx].s2;
            for i in d2_l_old..d2_l_cur.min(max_d2_len) {
                solver.add_clause([!d2_l[i], s2[i]]);
                clauses += 1;
            }
            for j in d2_r_old..d2_r_cur.min(max_d2_len) {
                solver.add_clause([!d2_r[j], s2[j]]);
                clauses += 1;
            }
            for i in d2_l_old..d2_l_cur {
                for j in 0..d2_r_cur {
                    let pos = i + j + 1;
                    if pos >= max_d2_len {
                        break;
                    }
                    solver.add_clause([!d2_l[i], !d2_r[j], s2[pos]]);
                    clauses += 1;
                }
            }
            for j in d2_r_old..d2_r_cur {
                for i in 0..d2_l_old {
                    let pos = i + j + 1;
                    if pos >= max_d2_len {
                        break;
                    }
                    solver.add_clause([!d2_l[i], !d2_r[j], s2[pos]]);
                    clauses += 1;
                }
            }
        }

        // 3b. Add 1-bit carry `c1`: d2_out = s2 + c1 (capped at max_d2_len).
        let s2_cur = self.nodes[node_idx].s2.len();
        let new_d2_len = s2_cur.saturating_add(1).min(max_d2_len);
        Self::extend_unary(
            solver,
            &mut self.nodes[node_idx].d2,
            new_d2_len,
            &mut self.vars_added,
            &mut self.clauses_added,
        );
        if !self.nodes[node_idx].c1_base_linked && !self.nodes[node_idx].d2.is_empty() {
            let d2_0 = self.nodes[node_idx].d2[0];
            solver.add_clause([!c1, d2_0]);
            clauses += 1;
            self.nodes[node_idx].c1_base_linked = true;
        }
        let s2_old = self.nodes[node_idx].s2_linked;
        if s2_cur > s2_old {
            let s2 = &self.nodes[node_idx].s2;
            let d2_out = &self.nodes[node_idx].d2;
            for k in s2_old..s2_cur {
                solver.add_clause([!s2[k], d2_out[k]]);
                clauses += 1;
                if k + 1 < max_d2_len {
                    solver.add_clause([!s2[k], !c1, d2_out[k + 1]]);
                    clauses += 1;
                }
            }
            self.nodes[node_idx].s2_linked = s2_cur;
        }

        self.clauses_added += clauses;
        self.nodes[node_idx].d0_left_synced = d0_l_cur;
        self.nodes[node_idx].d0_right_synced = d0_r_cur;
        self.nodes[node_idx].d1_left_synced = d1_l_cur;
        self.nodes[node_idx].d1_right_synced = d1_r_cur;
        self.nodes[node_idx].d2_left_synced = d2_l_cur;
        self.nodes[node_idx].d2_right_synced = d2_r_cur;

        self.nodes[node_idx].d0.len() > old_d0_out
            || self.nodes[node_idx].d1.len() > old_d1_out
            || self.nodes[node_idx].d2.len() > old_d2_out
    }

    fn cached_guard2(
        &mut self,
        solver: &mut impl SatInstance<L>,
        a: Bool<L>,
        b: Bool<L>,
    ) -> Bool<L> {
        *self.guard2.entry((a, b)).or_insert_with(|| {
            let v = solver.new_var();
            self.vars_added += 1;
            solver.add_clause([!v, !a, !b]);
            self.clauses_added += 1;
            v
        })
    }

    fn cached_guard3(
        &mut self,
        solver: &mut impl SatInstance<L>,
        a: Bool<L>,
        b: Bool<L>,
        c: Bool<L>,
    ) -> Bool<L> {
        *self.guard3.entry((a, b, c)).or_insert_with(|| {
            let v = solver.new_var();
            self.vars_added += 1;
            solver.add_clause([!v, !a, !b, !c]);
            self.clauses_added += 1;
            v
        })
    }

    /// Return exact per-query assumptions enforcing `sum <= target` (`target <= capacity`).
    pub(super) fn assume_le(
        &mut self,
        solver: &mut impl SatInstance<L>,
        target: usize,
    ) -> Vec<Bool<L>> {
        debug_assert!(target <= self.capacity);
        let mut out = Vec::with_capacity(3);
        let Some(root_idx) = self.root else {
            return out;
        };
        let b = self.base;
        let t2 = target / self.base_sq;
        let rem = target % self.base_sq;
        let t1 = rem / b;
        let t0 = rem % b;

        // 1. Forbid d2 >= t2 + 1.
        if let Some(&d2_over) = self.nodes[root_idx].d2.get(t2) {
            out.push(!d2_over);
        }

        // 2. Forbid d2 >= t2 && d1 >= t1 + 1.
        if t1 < b - 1 {
            if let Some(&d1_over) = self.nodes[root_idx].d1.get(t1) {
                if t2 == 0 {
                    out.push(!d1_over);
                } else if let Some(&d2_eq) = self.nodes[root_idx].d2.get(t2 - 1) {
                    out.push(self.cached_guard2(solver, d2_eq, d1_over));
                }
            }
        }

        // 3. Forbid d2 >= t2 && d1 >= t1 && d0 >= t0 + 1.
        if t0 < b - 1 {
            if let Some(&d0_over) = self.nodes[root_idx].d0.get(t0) {
                match (t2, t1) {
                    (0, 0) => out.push(!d0_over),
                    (0, _) => {
                        if let Some(&d1_eq) = self.nodes[root_idx].d1.get(t1 - 1) {
                            out.push(self.cached_guard2(solver, d1_eq, d0_over));
                        }
                    }
                    (_, 0) => {
                        if let Some(&d2_eq) = self.nodes[root_idx].d2.get(t2 - 1) {
                            out.push(self.cached_guard2(solver, d2_eq, d0_over));
                        }
                    }
                    (_, _) => {
                        if let (Some(&d2_eq), Some(&d1_eq)) = (
                            self.nodes[root_idx].d2.get(t2 - 1),
                            self.nodes[root_idx].d1.get(t1 - 1),
                        ) {
                            out.push(self.cached_guard3(solver, d2_eq, d1_eq, d0_over));
                        }
                    }
                }
            }
        }
        out
    }

    pub(super) fn clauses_added(&self) -> usize {
        self.clauses_added
    }

    pub(super) fn vars_added(&self) -> usize {
        self.vars_added
    }

    #[cfg(test)]
    pub(super) fn base(&self) -> usize {
        self.base
    }
}

/// Unified wrapper over exact unary, coarse unary, exact 2-digit modulo, and exact 3-digit radix totalizers.
pub(super) enum UnaryObjective<L: Lit> {
    Exact(StaticUnaryTotalizer<L>),
    Coarse {
        totalizer: StaticUnaryTotalizer<L>,
        delta: usize,
    },
    Modulo(StaticModuloTotalizer<L>),
    Radix3(StaticRadix3Totalizer<L>),
}

impl<L: Lit + Copy + Eq + std::hash::Hash> UnaryObjective<L> {
    pub(super) fn add_level(
        &mut self,
        solver: &mut impl SatInstance<L>,
        leaf: usize,
        trigger: Bool<L>,
        cost: usize,
    ) {
        match self {
            Self::Exact(tot) => tot.add_level(solver, leaf, trigger, cost),
            Self::Coarse { totalizer, delta } => {
                let level = cost / *delta;
                if level > 0 {
                    totalizer.add_level(solver, leaf, trigger, level);
                }
            }
            Self::Modulo(tot) => tot.add_level(solver, leaf, trigger, cost),
            Self::Radix3(tot) => tot.add_level(solver, leaf, trigger, cost),
        }
    }

    pub(super) fn assume_le(
        &mut self,
        solver: &mut impl SatInstance<L>,
        residual_target: usize,
    ) -> Vec<Bool<L>> {
        match self {
            Self::Exact(tot) => tot.assume_le(residual_target).into_iter().collect(),
            Self::Coarse { totalizer, delta } => {
                totalizer.assume_le(residual_target / *delta).into_iter().collect()
            }
            Self::Modulo(tot) => tot.assume_le(solver, residual_target),
            Self::Radix3(tot) => tot.assume_le(solver, residual_target),
        }
    }

    pub(super) fn clauses_added(&self) -> usize {
        match self {
            Self::Exact(tot) | Self::Coarse { totalizer: tot, .. } => tot.clauses_added(),
            Self::Modulo(tot) => tot.clauses_added(),
            Self::Radix3(tot) => tot.clauses_added(),
        }
    }

    pub(super) fn vars_added(&self) -> usize {
        match self {
            Self::Exact(tot) | Self::Coarse { totalizer: tot, .. } => tot.vars_added(),
            Self::Modulo(tot) => tot.vars_added(),
            Self::Radix3(tot) => tot.vars_added(),
        }
    }
}

/// Threshold-conditioned visit bounds and mandatory cross-train orders for one
/// active query target `T`.
pub(super) struct ThresholdBounds {
    pub(super) infeasible: bool,
    pub(super) lb: Vec<Vec<i32>>,
    pub(super) ub: Vec<Vec<i32>>,
    pub(super) forced: Vec<precedence::ForcedOrder>,
}

impl ThresholdBounds {
    pub(super) fn compute(
        problem: &Problem,
        objective: DelayCostType,
        pair_budget: &PairBudget,
        target: i32,
    ) -> Self {
        let chain_lb = precedence::chain_earliest(problem);
        let mut lb = chain_lb.clone();
        let mut ub: Vec<Vec<i32>> = problem
            .trains
            .iter()
            .map(|train| vec![i32::MAX; train.visits.len()])
            .collect();

        if target < 0 || (target as u64) < pair_budget.lower() {
            return Self {
                infeasible: true,
                lb,
                ub,
                forced: Vec::new(),
            };
        }

        let target_u64 = target as u64;
        let chain_visit_costs: Vec<Vec<u64>> = problem
            .trains
            .iter()
            .enumerate()
            .map(|(ti, train)| {
                (0..train.visits.len())
                    .map(|vi| train.visit_delay_cost(objective, vi, chain_lb[ti][vi]) as u64)
                    .collect()
            })
            .collect();

        let step_width: Option<u64> = match objective {
            DelayCostType::Continuous => Some(1),
            DelayCostType::InfiniteSteps60 => Some(60),
            DelayCostType::InfiniteSteps180 => Some(180),
            DelayCostType::InfiniteSteps360 => Some(360),
            DelayCostType::FiniteSteps1_3Min
            | DelayCostType::FiniteSteps1_5Min
            | DelayCostType::FiniteSteps123
            | DelayCostType::FiniteSteps12345
            | DelayCostType::FiniteSteps139 => None,
        };

        let mut forced_set: BTreeSet<((usize, usize), (usize, usize))> = BTreeSet::new();
        let mut forced: Vec<precedence::ForcedOrder> = Vec::new();

        const MAX_OUTER_PASSES: usize = 16;
        for _ in 0..MAX_OUTER_PASSES {
            // Compute current dynamic lower-bound cost across all visits.
            let mut dyn_visit_costs: Vec<Vec<u64>> = Vec::with_capacity(problem.trains.len());
            let mut total_dyn_min = 0u64;
            for (ti, train) in problem.trains.iter().enumerate() {
                let mut row = Vec::with_capacity(train.visits.len());
                for vi in 0..train.visits.len() {
                    let c = train.visit_delay_cost(objective, vi, lb[ti][vi]) as u64;
                    total_dyn_min = total_dyn_min.saturating_add(c);
                    row.push(c);
                }
                dyn_visit_costs.push(row);
            }
            if target_u64 < total_dyn_min {
                return Self {
                    infeasible: true,
                    lb,
                    ub,
                    forced,
                };
            }

            let mut ub_changed = false;
            if let Some(step) = step_width {
                for (ti, train) in problem.trains.iter().enumerate() {
                    let pair_excl = pair_budget
                        .lower()
                        .saturating_sub(pair_budget.matched_extra(ti));
                    for (vi, visit) in train.visits.iter().enumerate() {
                        let Some(aimed) = visit.aimed else {
                            continue;
                        };
                        // Sound lower bound on all visits other than (ti, vi):
                        // 1) static PairBudget excluding any matched pair on train `ti`,
                        // 2) dynamic `lb`-based lower bound without pair extras (no double counting).
                        let other_lb_static = pair_excl.saturating_sub(chain_visit_costs[ti][vi]);
                        let other_lb_dyn = total_dyn_min.saturating_sub(dyn_visit_costs[ti][vi]);
                        let other_lb = other_lb_static.max(other_lb_dyn);
                        if target_u64 < other_lb {
                            return Self {
                                infeasible: true,
                                lb,
                                ub,
                                forced,
                            };
                        }
                        let remaining = target_u64 - other_lb;
                        let max_delay = remaining.saturating_mul(step);
                        let new_ub_i128 = (aimed as i128).saturating_add(max_delay as i128);
                        let new_ub = if new_ub_i128 >= i32::MAX as i128 {
                            i32::MAX
                        } else if new_ub_i128 <= i32::MIN as i128 {
                            i32::MIN
                        } else {
                            new_ub_i128 as i32
                        };
                        if new_ub < ub[ti][vi] {
                            ub[ti][vi] = new_ub;
                            ub_changed = true;
                        }
                    }
                }
            }

            if propagate_bounds_bounded(problem, &mut lb, &mut ub, &forced) {
                return Self {
                    infeasible: true,
                    lb,
                    ub,
                    forced,
                };
            }

            let (discovered, orders_infeasible) = precedence::find_forced_orders(problem, &lb, &ub);
            if orders_infeasible {
                return Self {
                    infeasible: true,
                    lb,
                    ub,
                    forced,
                };
            }

            let mut added_order = false;
            for order in discovered {
                if forced_set.contains(&(order.second, order.first)) {
                    return Self {
                        infeasible: true,
                        lb,
                        ub,
                        forced,
                    };
                }
                if forced_set.insert((order.first, order.second)) {
                    forced.push(order);
                    added_order = true;
                }
            }

            if !added_order && !ub_changed {
                break;
            }
            if !added_order {
                // UB tightened on this pass without discovering new orders;
                // lb did not change, so another cost pass cannot tighten UB further.
                break;
            }
        }

        // Final dynamic cost check in case the last forced orders raised lb.
        let mut total_dyn_min = 0u64;
        for (ti, train) in problem.trains.iter().enumerate() {
            for vi in 0..train.visits.len() {
                total_dyn_min = total_dyn_min
                    .saturating_add(train.visit_delay_cost(objective, vi, lb[ti][vi]) as u64);
            }
        }
        if target_u64 < total_dyn_min {
            return Self {
                infeasible: true,
                lb,
                ub,
                forced,
            };
        }

        Self {
            infeasible: false,
            lb,
            ub,
            forced,
        }
    }

    /// Collect per-query assumptions from the current DDD timepoints and
    /// already-created `ResourceOrders` pair variables.
    ///
    /// Returns `(assumptions, ub_count, lb_count, order_count)`.
    pub(super) fn collect_assumptions<L: Lit + Copy>(
        &self,
        visits: &TiVec<VisitId, (usize, usize)>,
        visit_ids: &[Vec<VisitId>],
        occupations: &TiVec<VisitId, Occ<L>>,
        resource_orders: &ResourceOrders<L>,
    ) -> (Vec<Bool<L>>, usize, usize, usize) {
        let mut out = Vec::new();
        let mut ub_count = 0usize;
        let mut lb_count = 0usize;
        let mut order_count = 0usize;
        if self.infeasible {
            return (out, 0, 0, 0);
        }
        for (visit_id, &(ti, vi)) in visits.iter_enumerated() {
            let delays = &occupations[visit_id].delays;
            let earliest = delays[0].1;

            let lb_t = self.lb[ti][vi];
            if lb_t > earliest {
                // Largest existing timepoint t_k <= lb_t (strictly above earliest).
                let pos = delays.partition_point(|&(_, t)| t <= lb_t);
                if pos > 1 {
                    let (lit, t_k) = delays[pos - 1];
                    if t_k > earliest && t_k < i32::MAX && matches!(lit, Bool::Lit(_)) {
                        out.push(lit);
                        lb_count += 1;
                    }
                }
            }

            let ub_t = self.ub[ti][vi];
            if ub_t < i32::MAX {
                // Smallest existing timepoint t_k > ub_t (excluding sentinel i32::MAX).
                let pos = delays.partition_point(|&(_, t)| t <= ub_t);
                if pos < delays.len() {
                    let (lit, t_k) = delays[pos];
                    if t_k < i32::MAX && matches!(lit, Bool::Lit(_)) {
                        out.push(!lit);
                        ub_count += 1;
                    }
                }
            }
        }
        for order in &self.forced {
            let u1 = visit_ids[order.first.0][order.first.1].0;
            let u2 = visit_ids[order.second.0][order.second.1].0;
            if let Some(lit) = resource_orders.order_lit(u1, u2) {
                if matches!(lit, Bool::Lit(_)) {
                    out.push(lit);
                    order_count += 1;
                }
            }
        }
        (out, ub_count, lb_count, order_count)
    }
}

/// Cycle-safe Bellman-Ford propagation of train chains and forced orders.
/// Returns `true` iff the difference-constraint system is infeasible (either
/// `lb[ti][vi] > ub[ti][vi]` or a positive-weight cycle is detected).
fn propagate_bounds_bounded(
    problem: &Problem,
    lb: &mut [Vec<i32>],
    ub: &mut [Vec<i32>],
    forced_orders: &[precedence::ForcedOrder],
) -> bool {
    let total_visits: usize = problem.trains.iter().map(|t| t.visits.len()).sum();
    let max_rounds = total_visits.saturating_add(1);

    for round in 0..=max_rounds {
        let mut changed = false;

        for (ti, train) in problem.trains.iter().enumerate() {
            for vi in 0..train.visits.len().saturating_sub(1) {
                let p = train.visits[vi].travel_time;
                let next_lb = lb[ti][vi].saturating_add(p);
                if next_lb > lb[ti][vi + 1] {
                    lb[ti][vi + 1] = next_lb;
                    changed = true;
                }
            }
            for vi in (0..train.visits.len().saturating_sub(1)).rev() {
                let p = train.visits[vi].travel_time;
                if ub[ti][vi + 1] < i32::MAX {
                    let prev_ub = ub[ti][vi + 1].saturating_sub(p);
                    if prev_ub < ub[ti][vi] {
                        ub[ti][vi] = prev_ub;
                        changed = true;
                    }
                }
            }
        }

        for order in forced_orders {
            let (ft, fv) = order.first;
            let (st, sv) = order.second;
            let first_route = &problem.trains[ft];
            if fv + 1 < first_route.visits.len() {
                let exit_v = fv + 1;
                let new_second_lb = lb[ft][exit_v].saturating_add(order.gap);
                if new_second_lb > lb[st][sv] {
                    lb[st][sv] = new_second_lb;
                    changed = true;
                }
                if ub[st][sv] < i32::MAX {
                    let new_exit_ub = ub[st][sv].saturating_sub(order.gap);
                    if new_exit_ub < ub[ft][exit_v] {
                        ub[ft][exit_v] = new_exit_ub;
                        changed = true;
                    }
                }
            } else {
                let dur = first_route.visits[fv].travel_time.saturating_add(order.gap);
                let new_second_lb = lb[ft][fv].saturating_add(dur);
                if new_second_lb > lb[st][sv] {
                    lb[st][sv] = new_second_lb;
                    changed = true;
                }
                if ub[st][sv] < i32::MAX {
                    let new_first_ub = ub[st][sv].saturating_sub(dur);
                    if new_first_ub < ub[ft][fv] {
                        ub[ft][fv] = new_first_ub;
                        changed = true;
                    }
                }
            }
        }

        for (l_row, u_row) in lb.iter().zip(ub.iter()) {
            for (&l, &u) in l_row.iter().zip(u_row.iter()) {
                if l > u {
                    return true;
                }
            }
        }

        if !changed {
            return false;
        }
        if round == max_rounds {
            // Difference constraints changed after |V|+1 Bellman-Ford rounds =>
            // strictly positive-weight cycle => provably infeasible.
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problem::{Train, Visit};
    use satcoder::{SatResultWithCore, SatSolverWithCore};

    #[test]
    fn coarse_bucket_width_caps_buckets_at_limit() {
        assert_eq!(coarse_bucket_width(0), 1);
        assert_eq!(coarse_bucket_width(1), 1);
        assert_eq!(coarse_bucket_width(256), 1);
        assert_eq!(coarse_bucket_width(257), 2);
        assert_eq!(coarse_bucket_width(512), 2);
        assert_eq!(coarse_bucket_width(513), 3);
        for cap in [513usize, 1000, 5000, 24_440, 27_328, 100_000] {
            let delta = coarse_bucket_width(cap);
            assert!(delta >= 1);
            assert!(cap / delta <= COARSE_UNARY_MAX_BUCKETS);
        }
    }

    #[test]
    fn static_unary_totalizer_handles_zero_and_single_leaf() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let zero = StaticUnaryTotalizer::<satcoder::solvers::minisat::Lit>::new(0, 5);
        assert_eq!(zero.assume_le(0), None);
        assert_eq!(zero.capacity(), 5);

        let mut single = StaticUnaryTotalizer::new(1, 4);
        let x2 = solver.new_var();
        let x4 = solver.new_var();
        let x5 = solver.new_var();
        // Out-of-order insertion + level > capacity.
        single.add_level(&mut solver, 0, x4, 4);
        single.add_level(&mut solver, 0, x2, 2);
        single.add_level(&mut solver, 0, x5, 5);

        // x5 > capacity=4 must be permanently falsified.
        assert!(matches!(
            solver.solve_with_assumptions([x5]),
            SatResultWithCore::Unsat(_)
        ));
        // Under target 1, x2 (level 2) is UNSAT; under target 2, x2 is SAT and x4 is UNSAT;
        // raising back up to target 4 makes x4 SAT again on the same solver.
        for (target, lit, expect_sat) in [
            (1, x2, false),
            (2, x2, true),
            (3, x4, false),
            (4, x4, true),
            (0, x2, false),
        ] {
            let mut assumps = vec![lit];
            if let Some(a) = single.assume_le(target) {
                assumps.push(a);
            }
            let res = solver.solve_with_assumptions(assumps);
            assert_eq!(
                matches!(res, SatResultWithCore::Sat(_)),
                expect_sat,
                "target={target}"
            );
        }
    }

    #[test]
    fn static_unary_totalizer_exact_across_rising_falling_thresholds_and_out_of_order_levels() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let capacity = 7;
        let mut tot = StaticUnaryTotalizer::new(4, capacity);

        // Build monotone ladders for 4 leaves, adding levels in scrambled order
        // plus duplicate levels (simulating coarse buckets).
        let mut ladders: Vec<Vec<(Bool<_>, usize)>> = Vec::new();
        let specs: [&[usize]; 4] = [
            &[3, 1, 5, 3], // out of order + duplicate level 3
            &[2, 4],
            &[1, 1, 2],
            &[4, 2, 6],
        ];
        for (leaf, &levels) in specs.iter().enumerate() {
            let mut vars = Vec::new();
            for &lvl in levels {
                let v = solver.new_var();
                tot.add_level(&mut solver, leaf, v, lvl);
                vars.push((v, lvl));
            }
            // Also enforce monotone ladder among distinct levels sorted ascending.
            let mut sorted = vars.clone();
            sorted.sort_by_key(|&(_, lvl)| lvl);
            for w in sorted.windows(2) {
                if w[0].1 < w[1].1 {
                    SatInstance::add_clause(&mut solver, [!w[1].0, w[0].0]);
                }
            }
            ladders.push(vars);
        }

        // Verify rising, falling, and edge targets (including capacity=7 and 0)
        // against every subset of chosen leaf levels (one representative per leaf).
        let reps: Vec<Vec<(Option<Bool<_>>, usize)>> = ladders
            .iter()
            .map(|vars| {
                let mut r = vec![(None, 0usize)];
                for &(v, lvl) in vars {
                    r.push((Some(v), lvl));
                }
                r
            })
            .collect();

        for target in [3usize, 6, 0, 7, 2, 5, 1, 4] {
            let bound_lit = tot.assume_le(target);
            for &(v0, c0) in &reps[0] {
                for &(v1, c1) in &reps[1] {
                    for &(v2, c2) in &reps[2] {
                        for &(v3, c3) in &reps[3] {
                            let mut assumps = Vec::new();
                            if let Some(b) = bound_lit {
                                assumps.push(b);
                            }
                            for lit in [v0, v1, v2, v3].into_iter().flatten() {
                                assumps.push(lit);
                            }
                            let expected_sat = c0 + c1 + c2 + c3 <= target;
                            let actual_sat = matches!(
                                solver.solve_with_assumptions(assumps),
                                SatResultWithCore::Sat(_)
                            );
                            assert_eq!(
                                actual_sat, expected_sat,
                                "target={target} levels=({c0},{c1},{c2},{c3})"
                            );
                        }
                    }
                }
            }
        }
        assert!(tot.clauses_added() > 0);
        assert!(tot.vars_added() > 0);
    }

    #[test]
    fn static_unary_totalizer_capacity_zero_falsifies_any_positive_level() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let mut tot = StaticUnaryTotalizer::new(2, 0);
        let a = solver.new_var();
        let b = solver.new_var();
        tot.add_level(&mut solver, 0, a, 1);
        tot.add_level(&mut solver, 1, b, 0);
        assert_eq!(tot.assume_le(0), None);
        assert!(matches!(
            solver.solve_with_assumptions([a]),
            SatResultWithCore::Unsat(_)
        ));
        assert!(matches!(
            solver.solve_with_assumptions([b]),
            SatResultWithCore::Sat(_)
        ));
    }

    #[test]
    fn threshold_bounds_preserves_all_feasible_schedules_and_detects_forced_orders() {
        // Train 0 must finish resource 1 in [0, 10] if target is tight, forcing Train 0 -> Train 1.
        let problem = Problem {
            name: "threshold-bounds-forced".into(),
            conflicts: vec![(1, 1)],
            trains: vec![
                Train {
                    visits: vec![Visit {
                        resource_id: 1,
                        earliest: 0,
                        aimed: Some(0),
                        travel_time: 10,
                    }],
                },
                Train {
                    visits: vec![Visit {
                        resource_id: 1,
                        earliest: 5,
                        aimed: Some(20),
                        travel_time: 10,
                    }],
                },
            ],
        };

        // Under Continuous:
        // - If T0 goes first: t0=0 (cost 0), t1=10 (cost 0) => total cost = 0.
        // - If T1 goes first: t1=5 (cost 0), t0=15 (cost 15) => total cost = 15.
        let pair_budget = PairBudget::new(&problem, DelayCostType::Continuous, 0);
        let tight = ThresholdBounds::compute(&problem, DelayCostType::Continuous, &pair_budget, 10);
        assert!(!tight.infeasible);
        // Since exit_lb(T1) = 15 > ub(T0) = 10, T0 -> T1 MUST be forced!
        assert_eq!(tight.forced.len(), 1);
        assert_eq!(tight.forced[0].first, (0, 0));
        assert_eq!(tight.forced[0].second, (1, 0));
        assert_eq!(tight.lb[1][0], 10);

        // Under target 20, T1 -> T0 (cost 15) is feasible, so no forced order!
        let loose = ThresholdBounds::compute(&problem, DelayCostType::Continuous, &pair_budget, 20);
        assert!(!loose.infeasible);
        assert!(loose.forced.is_empty());

        // Check FiniteSteps123 leaves ub unconstrained and never falsely rejects feasible schedules.
        let pb_fin = PairBudget::new(&problem, DelayCostType::FiniteSteps123, 0);
        let fin = ThresholdBounds::compute(&problem, DelayCostType::FiniteSteps123, &pb_fin, 0);
        assert!(!fin.infeasible);
        assert_eq!(fin.ub[0][0], i32::MAX);
        assert_eq!(fin.ub[1][0], i32::MAX);

        // Check InfiniteSteps180 boundary precision:
        // aimed = 0, target = 0 => ub = 0 (delay 0 has cost 0, delay 1 has cost 1 > 0).
        // exit_lb(T1) = 15 > ub(T0) = 0 => T0 -> T1 forced!
        let pb_inf = PairBudget::new(&problem, DelayCostType::InfiniteSteps180, 0);
        let inf = ThresholdBounds::compute(&problem, DelayCostType::InfiniteSteps180, &pb_inf, 0);
        assert!(!inf.infeasible);
        assert_eq!(inf.ub[0][0], 0);
        assert_eq!(inf.forced.len(), 1);
        assert_eq!(inf.forced[0].first, (0, 0));
        assert_eq!(inf.forced[0].second, (1, 0));
    }

    #[test]
    fn threshold_bounds_detects_infeasibility_with_cycles_and_pair_budget() {
        // Two identical trains competing for resource 1 with travel_time = 10 and aimed = 0.
        // Any schedule has cost >= 10 (Continuous).
        let problem = Problem {
            name: "threshold-bounds-infeasible".into(),
            conflicts: vec![(1, 1)],
            trains: vec![
                Train {
                    visits: vec![Visit {
                        resource_id: 1,
                        earliest: 0,
                        aimed: Some(0),
                        travel_time: 10,
                    }],
                },
                Train {
                    visits: vec![Visit {
                        resource_id: 1,
                        earliest: 0,
                        aimed: Some(0),
                        travel_time: 10,
                    }],
                },
            ],
        };
        let pb = PairBudget::new(&problem, DelayCostType::Continuous, 0);
        assert_eq!(pb.lower(), 10);
        // Target below pair_budget lower bound => immediately infeasible.
        let b9 = ThresholdBounds::compute(&problem, DelayCostType::Continuous, &pb, 9);
        assert!(b9.infeasible);
        // Target = 10 => feasible (ub = 10 for both; either order works).
        let b10 = ThresholdBounds::compute(&problem, DelayCostType::Continuous, &pb, 10);
        assert!(!b10.infeasible);

        // Positive-weight cycle termination check via propagate_bounds_bounded directly:
        let mut lb = vec![vec![0], vec![0]];
        let mut ub = vec![vec![i32::MAX], vec![i32::MAX]];
        let cycle = vec![
            precedence::ForcedOrder {
                first: (0, 0),
                second: (1, 0),
                gap: 0,
            },
            precedence::ForcedOrder {
                first: (1, 0),
                second: (0, 0),
                gap: 0,
            },
        ];
        assert!(propagate_bounds_bounded(&problem, &mut lb, &mut ub, &cycle));
    }

    #[test]
    fn modulo_base_squares_cover_capacity_plus_one() {
        for cap in [0usize, 1, 2, 3, 4, 8, 9, 15, 16, 513, 699, 14_312, 14_397, 30_000] {
            let m = modulo_base(cap);
            assert!(m >= 2, "cap={cap} m={m}");
            assert!(m * m >= cap + 1, "cap={cap} m={m}");
            if m > 2 {
                assert!((m - 1) * (m - 1) < cap + 1, "cap={cap} m={m}");
            }
        }
    }

    #[test]
    fn static_modulo_totalizer_handles_zero_and_single_leaf_exact_boundaries() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let mut zero = StaticModuloTotalizer::<satcoder::solvers::minisat::Lit>::new(0, 20, 5);
        assert!(zero.assume_le(&mut solver, 0).is_empty());
        assert_eq!(zero.modulus(), 5);

        // Single leaf with M = 5, capacity = 19 (q_cap = 3, r_cap = 4).
        let mut single = StaticModuloTotalizer::new(1, 19, 5);
        let levels = [18usize, 4, 10, 14, 7, 19, 20];
        let mut vars = Vec::new();
        for &lvl in &levels {
            let v = solver.new_var();
            single.add_level(&mut solver, 0, v, lvl);
            vars.push((v, lvl));
        }
        // Enforce monotone ladder for distinct levels <= capacity.
        let mut sorted: Vec<_> = vars.iter().copied().filter(|&(_, l)| l <= 19).collect();
        sorted.sort_by_key(|&(_, l)| l);
        for w in sorted.windows(2) {
            SatInstance::add_clause(&mut solver, [!w[1].0, w[0].0]);
        }

        // Level 20 > capacity=19 must be permanently UNSAT.
        let x20 = vars.iter().find(|&&(_, l)| l == 20).unwrap().0;
        assert!(matches!(
            solver.solve_with_assumptions([x20]),
            SatResultWithCore::Unsat(_)
        ));

        // Test rising, falling, and exact boundary targets across M multiples.
        for target in [0usize, 3, 4, 5, 6, 7, 9, 10, 13, 14, 17, 18, 19, 10, 19, 4] {
            let bound = single.assume_le(&mut solver, target);
            for &(v, lvl) in &sorted {
                let mut assumps = bound.clone();
                assumps.push(v);
                let sat = matches!(
                    solver.solve_with_assumptions(assumps),
                    SatResultWithCore::Sat(_)
                );
                assert_eq!(sat, lvl <= target, "target={target} lvl={lvl}");
            }
        }
    }

    #[test]
    fn static_modulo_totalizer_exact_across_carries_out_of_order_and_rising_falling_targets() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        // M = 5, capacity = 23 (q_cap = 4, r_cap = 3): exercises multi-level
        // carries, sum == M, sum > M, exact boundary targets, and target rises.
        let capacity = 23usize;
        let modulus = 5usize;
        let mut tot = StaticModuloTotalizer::new(4, capacity, modulus);

        let specs: [&[usize]; 4] = [
            &[8, 3, 11, 5, 3], // out of order + duplicate + across M=5 multiples
            &[9, 4, 1],
            &[6, 2, 10],
            &[4, 7, 12],
        ];
        let mut ladders: Vec<Vec<(Bool<_>, usize)>> = Vec::new();
        for (leaf, &levels) in specs.iter().enumerate() {
            let mut vars = Vec::new();
            for &lvl in levels {
                let v = solver.new_var();
                tot.add_level(&mut solver, leaf, v, lvl);
                vars.push((v, lvl));
            }
            let mut sorted = vars.clone();
            sorted.sort_by_key(|&(_, lvl)| lvl);
            for w in sorted.windows(2) {
                if w[0].1 < w[1].1 {
                    SatInstance::add_clause(&mut solver, [!w[1].0, w[0].0]);
                }
            }
            ladders.push(vars);
        }

        let reps: Vec<Vec<(Option<Bool<_>>, usize)>> = ladders
            .iter()
            .map(|vars| {
                let mut r = vec![(None, 0usize)];
                for &(v, lvl) in vars {
                    r.push((Some(v), lvl));
                }
                r
            })
            .collect();

        // Check scrambled sequence of rising and falling targets across M boundaries.
        for target in [10usize, 19, 4, 5, 6, 23, 14, 15, 16, 0, 22, 11, 20] {
            let bound = tot.assume_le(&mut solver, target);
            for &(v0, c0) in &reps[0] {
                for &(v1, c1) in &reps[1] {
                    for &(v2, c2) in &reps[2] {
                        for &(v3, c3) in &reps[3] {
                            let mut assumps = bound.clone();
                            for lit in [v0, v1, v2, v3].into_iter().flatten() {
                                assumps.push(lit);
                            }
                            let expected_sat = c0 + c1 + c2 + c3 <= target;
                            let actual_sat = matches!(
                                solver.solve_with_assumptions(assumps),
                                SatResultWithCore::Sat(_)
                            );
                            assert_eq!(
                                actual_sat, expected_sat,
                                "target={target} levels=({c0},{c1},{c2},{c3})"
                            );
                        }
                    }
                }
            }
        }
        assert!(tot.clauses_added() > 0);
        assert!(tot.vars_added() > 0);
    }

    #[test]
    fn static_modulo_totalizer_capacity_zero_and_over_capacity_levels() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let mut tot = StaticModuloTotalizer::new(2, 0, 2);
        let a = solver.new_var();
        let b = solver.new_var();
        tot.add_level(&mut solver, 0, a, 1);
        tot.add_level(&mut solver, 1, b, 0);
        assert!(tot.assume_le(&mut solver, 0).is_empty());
        assert!(matches!(
            solver.solve_with_assumptions([a]),
            SatResultWithCore::Unsat(_)
        ));
        assert!(matches!(
            solver.solve_with_assumptions([b]),
            SatResultWithCore::Sat(_)
        ));
    }

    #[test]
    fn radix3_base_cubes_cover_capacity_plus_one() {
        for cap in [0usize, 1, 7, 8, 26, 27, 512, 513, 1099, 14_397, 23_468, 24_974, 30_000] {
            let b = radix3_base(cap);
            assert!(b >= 2, "cap={cap} b={b}");
            assert!(b * b * b >= cap + 1, "cap={cap} b={b}");
            if b > 2 {
                assert!((b - 1) * (b - 1) * (b - 1) < cap + 1, "cap={cap} b={b}");
            }
        }
    }

    #[test]
    fn static_radix3_totalizer_handles_zero_and_single_leaf_exact_boundaries() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let mut zero = StaticRadix3Totalizer::<satcoder::solvers::minisat::Lit>::new(0, 26, 3);
        assert!(zero.assume_le(&mut solver, 0).is_empty());
        assert_eq!(zero.base(), 3);

        // Single leaf with B = 3 (B^2 = 9, B^3 = 27), capacity = 25 (2*9 + 2*3 + 1).
        let mut single = StaticRadix3Totalizer::new(1, 25, 3);
        let levels = [25usize, 1, 8, 9, 10, 17, 18, 24, 26, 3, 6];
        let mut vars = Vec::new();
        for &lvl in &levels {
            let v = solver.new_var();
            single.add_level(&mut solver, 0, v, lvl);
            vars.push((v, lvl));
        }
        let mut sorted: Vec<_> = vars.iter().copied().filter(|&(_, l)| l <= 25).collect();
        sorted.sort_by_key(|&(_, l)| l);
        for w in sorted.windows(2) {
            SatInstance::add_clause(&mut solver, [!w[1].0, w[0].0]);
        }
        let x26 = vars.iter().find(|&&(_, l)| l == 26).unwrap().0;
        assert!(matches!(
            solver.solve_with_assumptions([x26]),
            SatResultWithCore::Unsat(_)
        ));
        for target in [0usize, 1, 2, 3, 5, 8, 9, 10, 17, 18, 23, 24, 25, 9, 25, 2] {
            let bound = single.assume_le(&mut solver, target);
            for &(v, lvl) in &sorted {
                let mut assumps = bound.clone();
                assumps.push(v);
                let sat = matches!(
                    solver.solve_with_assumptions(assumps),
                    SatResultWithCore::Sat(_)
                );
                assert_eq!(sat, lvl <= target, "target={target} lvl={lvl}");
            }
        }
    }

    #[test]
    fn static_radix3_totalizer_exact_across_chained_carries_and_rising_falling_targets() {
        let mut solver = satcoder::solvers::minisat::Solver::new();
        // B = 3 (B^2 = 9, B^3 = 27), capacity = 25: exercises chained d0->c0->s1->wrap1->c1->d2
        // carries, c1a vs wrap1 mutual exclusion, out-of-order arrivals, and target rises.
        let capacity = 25usize;
        let base = 3usize;
        let mut tot = StaticRadix3Totalizer::new(4, capacity, base);

        let specs: [&[usize]; 4] = [
            &[8, 2, 11, 5, 14], // crosses B=3 and B^2=9 multiples out of order
            &[7, 4, 1, 10],
            &[6, 3, 9, 13],
            &[5, 8, 2, 12],
        ];
        let mut ladders: Vec<Vec<(Bool<_>, usize)>> = Vec::new();
        for (leaf, &levels) in specs.iter().enumerate() {
            let mut vars = Vec::new();
            for &lvl in levels {
                let v = solver.new_var();
                tot.add_level(&mut solver, leaf, v, lvl);
                vars.push((v, lvl));
            }
            let mut sorted = vars.clone();
            sorted.sort_by_key(|&(_, lvl)| lvl);
            for w in sorted.windows(2) {
                if w[0].1 < w[1].1 {
                    SatInstance::add_clause(&mut solver, [!w[1].0, w[0].0]);
                }
            }
            ladders.push(vars);
        }

        let reps: Vec<Vec<(Option<Bool<_>>, usize)>> = ladders
            .iter()
            .map(|vars| {
                let mut r = vec![(None, 0usize)];
                for &(v, lvl) in vars {
                    r.push((Some(v), lvl));
                }
                r
            })
            .collect();

        // Check scrambled sequence including exact B=3 and B^2=9 carry boundaries and B=2 edge!
        for target in [8usize, 18, 2, 3, 9, 25, 17, 0, 24, 11, 19, 6, 15] {
            let bound = tot.assume_le(&mut solver, target);
            for &(v0, c0) in &reps[0] {
                for &(v1, c1) in &reps[1] {
                    for &(v2, c2) in &reps[2] {
                        for &(v3, c3) in &reps[3] {
                            let mut assumps = bound.clone();
                            for lit in [v0, v1, v2, v3].into_iter().flatten() {
                                assumps.push(lit);
                            }
                            let expected_sat = c0 + c1 + c2 + c3 <= target;
                            let actual_sat = matches!(
                                solver.solve_with_assumptions(assumps),
                                SatResultWithCore::Sat(_)
                            );
                            assert_eq!(
                                actual_sat, expected_sat,
                                "target={target} levels=({c0},{c1},{c2},{c3})"
                            );
                        }
                    }
                }
            }
        }
        assert!(tot.clauses_added() > 0);
        assert!(tot.vars_added() > 0);
    }

    #[test]
    fn static_radix3_totalizer_binary_base_two_exact_on_all_combinations() {
        // B = 2 (minimum base, B^2 = 4, B^3 = 8), capacity = 7: stress-tests B-2 == 0
        // and Stage 2b carry wrap (`c1a` vs `wrap1`) on every 3-leaf combination.
        let mut solver = satcoder::solvers::minisat::Solver::new();
        let mut tot = StaticRadix3Totalizer::new(3, 7, 2);
        let mut leaf_vars: Vec<Vec<(Option<Bool<_>>, usize)>> = Vec::new();
        for leaf in 0..3 {
            let mut row = vec![(None, 0usize)];
            let mut vs = Vec::new();
            for lvl in [3usize, 1, 2, 4] {
                let v = solver.new_var();
                tot.add_level(&mut solver, leaf, v, lvl);
                vs.push((v, lvl));
                row.push((Some(v), lvl));
            }
            vs.sort_by_key(|&(_, l)| l);
            for w in vs.windows(2) {
                SatInstance::add_clause(&mut solver, [!w[1].0, w[0].0]);
            }
            leaf_vars.push(row);
        }
        for target in [0usize, 1, 2, 3, 4, 5, 6, 7, 3, 7, 1] {
            let bound = tot.assume_le(&mut solver, target);
            for &(v0, c0) in &leaf_vars[0] {
                for &(v1, c1) in &leaf_vars[1] {
                    for &(v2, c2) in &leaf_vars[2] {
                        let mut assumps = bound.clone();
                        for lit in [v0, v1, v2].into_iter().flatten() {
                            assumps.push(lit);
                        }
                        let actual_sat = matches!(
                            solver.solve_with_assumptions(assumps),
                            SatResultWithCore::Sat(_)
                        );
                        assert_eq!(actual_sat, c0 + c1 + c2 <= target, "target={target} ({c0},{c1},{c2})");
                    }
                }
            }
        }
    }
}
