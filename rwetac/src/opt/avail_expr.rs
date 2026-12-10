//! Available expressions analysis and common subexpression elimination.
//!
//! An expression (such as `x + y` or `-x`) is *available* at a program point if
//! on every path from the entry to that point the expression was evaluated and
//! none of its operands was assigned afterwards. This is a **forward must**
//! analysis: facts flow from predecessors to successors, and facts are combined
//! with set intersection at join points.
//!
//! Only pure unary and binary operations on variables and immediates are
//! tracked, with operands of commutative operations canonicalized so that
//! equivalent forms such as `a + b` and `b + a` share the same representation.
//!
//! The analysis results are used by common subexpression elimination (CSE) to
//! avoid recomputing an expression whose value is already available.

use crate::opt::cfg::{self, Cfg};
use crate::opt::liveness;
use crate::opt::solver::{Analysis, AnalysisResults};
use crate::wtac::wtac_ast::{self, Instruction};
use std::collections::{HashMap, HashSet, VecDeque};
use tracing::{debug, instrument};

/// A binary or unary expression.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Expr {
    Binary {
        op: wtac_ast::BinaryOp,
        src1: wtac_ast::Value,
        src2: wtac_ast::Value,
        t: wtac_ast::WType,
    },
    Unary {
        op: wtac_ast::UnaryOp,
        src: wtac_ast::Value,
        t: wtac_ast::WType,
    },
}

impl Expr {
    /// Returns `true` if any operand is a `Value::Var` satisfying `pred`.
    fn uses_var_matching(&self, pred: impl Fn(&str) -> bool) -> bool {
        let matches_var =
            |v: &wtac_ast::Value| matches!(v, wtac_ast::Value::Var(name) if pred(name));
        match self {
            Expr::Binary { src1, src2, .. } => matches_var(src1) || matches_var(src2),
            Expr::Unary { src, .. } => matches_var(src),
        }
    }

    fn uses_var(&self, var: &str) -> bool {
        self.uses_var_matching(|name| name == var)
    }

    fn uses_any(&self, vars: &HashSet<String>) -> bool {
        self.uses_var_matching(|name| vars.contains(name))
    }

    fn wt(&self) -> &wtac_ast::WType {
        match self {
            Expr::Binary { t, .. } | Expr::Unary { t, .. } => t,
        }
    }

    /// Creates an `Expr` when the given instruction is a binary or unary operation
    fn from_instr(instr: &Instruction) -> Option<Self> {
        match instr {
            Instruction::Binary {
                op,
                src1,
                src2,
                dst: wtac_ast::Value::Var(_),
                t,
            } if is_pure_operand(src1) && is_pure_operand(src2) => {
                let (src1, src2) = if is_commutative(op) && src1 > src2 {
                    (src2.clone(), src1.clone())
                } else {
                    (src1.clone(), src2.clone())
                };
                Some(Expr::Binary {
                    op: op.clone(),
                    src1,
                    src2,
                    t: t.clone(),
                })
            }
            Instruction::Unary {
                op,
                src,
                dst: wtac_ast::Value::Var(_),
                t,
            } if is_pure_operand(src) => Some(Expr::Unary {
                op: op.clone(),
                src: src.clone(),
                t: t.clone(),
            }),
            _ => None,
        }
    }
}

fn is_commutative(op: &wtac_ast::BinaryOp) -> bool {
    matches!(
        op,
        wtac_ast::BinaryOp::Add
            | wtac_ast::BinaryOp::Mult
            | wtac_ast::BinaryOp::And
            | wtac_ast::BinaryOp::Or
            | wtac_ast::BinaryOp::Eq
            | wtac_ast::BinaryOp::Neq
    )
}

/// Returns false when `v` is  `Value::Mem` (should not appear in `Unary`/`Binary`, guarded for soundness).
fn is_pure_operand(v: &wtac_ast::Value) -> bool {
    matches!(v, wtac_ast::Value::Var(_) | wtac_ast::Value::Imm(_, _))
}

/// Forward must analysis: computes which expressions are available at each program point.
///
/// It holds the names of the globals, because a call may write any of them.
#[derive(Debug, Clone)]
pub struct AvailableExpressionsAnalysis {
    globals: HashSet<String>,
}

impl AvailableExpressionsAnalysis {
    /// Takes the globals from `cfg`.
    pub fn new(cfg: &Cfg) -> Self {
        AvailableExpressionsAnalysis {
            globals: cfg.globals.keys().cloned().collect(),
        }
    }
}

impl Analysis for AvailableExpressionsAnalysis {
    /// Set of available expressions
    type Fact = HashSet<Expr>;

    /// Intersection of all predecessor out-facts (must analysis).
    fn combine(&self, facts: &[&Self::Fact]) -> Self::Fact {
        let mut all_set = HashSet::new();

        // Start with the union of all facts, then keep only the expressions available in every fact
        for fact in facts {
            all_set.extend(fact.iter().cloned());
        }
        for fact in facts {
            all_set.retain(|x| fact.contains(x));
        }
        all_set
    }

    /// `OUT = (IN ∪ gen ) - KILL`
    ///
    /// Adds the new expression (if any), then kills
    /// every expression that mentions the defined variable.
    /// By generating before killing we ensure that in cases like `x = x + 1`
    /// the expression `x + 1` is immediately killed.
    fn flow(
        &self,
        in_fact: &Self::Fact,
        lab_instr: (usize, &crate::wtac::wtac_ast::Instruction),
    ) -> Self::Fact {
        let mut out_fact = in_fact.clone();

        // GEN: add the expression if the instruction is a binary or unary operation
        if let Some(expr) = Expr::from_instr(lab_instr.1) {
            out_fact.insert(expr);
        }

        // KILLS at a call: the callee may write any global,
        // so any expression that references any global variable is killed
        if let Instruction::FCall { .. } = lab_instr.1 {
            out_fact.retain(|expr| !expr.uses_any(&self.globals));
        }

        // KILLS: every expression that mentions the defined variable
        if let Some(def) = liveness::def_of_instr(lab_instr.1) {
            out_fact.retain(|expr| !expr.uses_var(&def));
        }

        out_fact
    }

    fn direction() -> super::solver::Direction {
        super::solver::Direction::Forwards
    }

    fn initial_fact(&self) -> Self::Fact {
        HashSet::new()
    }

    /// Seeds the out-fact of every block except the entry with all expressions of
    /// the function, and the entry with the empty set.
    ///
    /// Must analyses start from the top: with the empty set, a loop header
    /// would intersect with the empty out-fact of its back edge and never
    /// keep an expression. The iteration removes the expressions that do not hold.
    fn init_facts(&self, cfg: &Cfg) -> (HashMap<usize, Self::Fact>, HashMap<usize, Self::Fact>) {
        let mut in_facts = HashMap::new();
        let mut out_facts = HashMap::new();

        let all_expressions = all_expressions(cfg);

        // The in-facts are recomputed from the predecessors, except at the entry.
        for block_id in cfg.blocks.keys() {
            in_facts.insert(*block_id, self.initial_fact());
            let out = if *block_id == cfg.get_entry() {
                HashSet::new()
            } else {
                all_expressions.clone()
            };
            out_facts.insert(*block_id, out);
        }

        (in_facts, out_facts)
    }

    fn describe_fact(&self, fact: &Self::Fact) -> Vec<String> {
        fact.iter()
            .map(|e| match e {
                Expr::Binary { op, src1, src2, .. } => format!("{src1} {op} {src2}"),
                Expr::Unary { op, src, .. } => format!("{op} {src}"),
            })
            .collect()
    }
}

/// Returns every expression `Expr` in the function: the start value of the must analysis.
fn all_expressions(cfg: &Cfg) -> HashSet<Expr> {
    cfg.blocks
        .values()
        .flat_map(|block| block.lab_instructions.iter())
        .filter_map(|(_, instr)| Expr::from_instr(instr))
        .collect()
}

/// Identifies an instruction within a [`Cfg`] by `(block_id, index_in_block)`.
type InstrLoc = (usize, usize);

/// Whether a rewritten instruction was an original evaluation site or a
/// redundant site replaced by a copy from the CSE temporary.
enum CseRewrite {
    Eval(String),
    Redundant(String),
}

/// Eliminates redundant computations of pure unary and binary expressions using
/// the results of [`AvailableExpressionsAnalysis`].
///
/// For each connected group of redundant evaluations and their reaching
/// evaluation sites, allocates a fresh local temporary `cse.k`, rewrites each
/// reaching evaluation `d = expr` into `cse.k = expr; d = cse.k`, and replaces
/// each redundant evaluation `d2 = expr` with `d2 = cse.k`.
///
/// Returns `true` if any instruction was rewritten.
#[instrument(skip(cfg, res), level = "Debug")]
pub fn cse(cfg: &mut Cfg, res: &AnalysisResults<AvailableExpressionsAnalysis>) -> bool {
    let reachable = reachable_blocks(cfg);
    let mut block_ids: Vec<usize> = reachable.into_iter().collect();
    block_ids.sort_unstable();

    // Collect redundant sites in deterministic program order, grouped by canonical `Expr`.
    let mut expr_order: Vec<Expr> = Vec::new();
    let mut redundant_by_expr: HashMap<Expr, Vec<InstrLoc>> = HashMap::new();
    for &block_id in &block_ids {
        let block = cfg.get_block(block_id);
        for (pos, (instr_id, instr)) in block.lab_instructions.iter().enumerate() {
            if let Some(expr) = Expr::from_instr(instr)
                && res.instr_in(block_id, *instr_id).contains(&expr)
            {
                redundant_by_expr
                    .entry(expr.clone())
                    .or_insert_with(|| {
                        expr_order.push(expr);
                        Vec::new()
                    })
                    .push((block_id, pos));
            }
        }
    }

    if expr_order.is_empty() {
        return false;
    }

    let mut used_names = collect_used_names(cfg);
    let mut next_cse_idx = 0usize;
    let mut rewrites_by_block: HashMap<usize, Vec<(usize, CseRewrite)>> = HashMap::new();

    for expr in expr_order {
        let redundant_locs = &redundant_by_expr[&expr];
        let mut items: Vec<(InstrLoc, HashSet<InstrLoc>)> = Vec::new();
        for &r_loc in redundant_locs {
            let evals = find_reaching_evals(cfg, res, &expr, r_loc);
            if !evals.is_empty() {
                items.push((r_loc, evals));
            }
        }

        for (comp_rs, comp_evals) in connected_components(&items) {
            let cse_name = alloc_cse_temp(cfg, expr.wt(), &mut used_names, &mut next_cse_idx);
            for (block_id, pos) in comp_evals {
                rewrites_by_block
                    .entry(block_id)
                    .or_default()
                    .push((pos, CseRewrite::Eval(cse_name.clone())));
            }
            for (block_id, pos) in comp_rs {
                rewrites_by_block
                    .entry(block_id)
                    .or_default()
                    .push((pos, CseRewrite::Redundant(cse_name.clone())));
            }
        }
    }

    if rewrites_by_block.is_empty() {
        return false;
    }

    for (block_id, mut rewrites) in rewrites_by_block {
        let block = cfg.get_block_mut(block_id);
        // Apply from highest index to lowest so inserting an instruction at an
        // evaluation site never shifts earlier indices in the same block.
        rewrites.sort_by(|a, b| b.0.cmp(&a.0));
        for (pos, rewrite) in rewrites {
            let orig_instr = block.lab_instructions[pos].1.clone();
            match rewrite {
                CseRewrite::Eval(cse_name) => {
                    let (compute_instr, copy_instr) = rewrite_eval_instr(&orig_instr, &cse_name);
                    debug!("CSE eval split: {} -> {} ; {}", orig_instr, compute_instr, copy_instr);
                    block.lab_instructions.splice(
                        pos..=pos,
                        [(0, compute_instr), (0, copy_instr)],
                    );
                }
                CseRewrite::Redundant(cse_name) => {
                    let copy_instr = rewrite_redundant_instr(&orig_instr, &cse_name);
                    debug!("CSE eliminate: {} -> {}", orig_instr, copy_instr);
                    block.lab_instructions[pos].1 = copy_instr;
                }
            }
        }
        for (idx, (instr_id, _)) in block.lab_instructions.iter_mut().enumerate() {
            *instr_id = cfg::get_instr_id(block_id, idx);
        }
    }

    true
}

/// Returns all block IDs reachable from the CFG entry block.
fn reachable_blocks(cfg: &Cfg) -> HashSet<usize> {
    let mut visited = HashSet::new();
    let mut worklist = vec![cfg.get_entry()];
    while let Some(block_id) = worklist.pop() {
        if !visited.insert(block_id) {
            continue;
        }
        for &succ in &cfg.get_block(block_id).succs {
            if !visited.contains(&succ) {
                worklist.push(succ);
            }
        }
    }
    visited
}

/// Searches backward along CFG paths from `redundant_loc` to find all closest
/// non-redundant evaluations of `expr`.
///
/// Other redundant evaluations of `expr` encountered on the way are skipped over
/// so chains of redundant instructions collapse onto the original computation(s).
fn find_reaching_evals(
    cfg: &Cfg,
    res: &AnalysisResults<AvailableExpressionsAnalysis>,
    expr: &Expr,
    redundant_loc: InstrLoc,
) -> HashSet<InstrLoc> {
    let (r_block, r_pos) = redundant_loc;
    let mut evals = HashSet::new();
    // Only tracks blocks scanned from their end, so a back-edge into `r_block`
    // still scans instructions after `r_pos`.
    let mut visited_blocks = HashSet::new();
    let mut block_worklist = Vec::new();

    let found_in_prefix = match r_pos.checked_sub(1) {
        Some(prev_pos) => scan_block_backward(cfg, res, expr, r_block, prev_pos, &mut evals),
        None => false,
    };
    if !found_in_prefix {
        block_worklist.extend(cfg.get_block(r_block).preds.iter().copied());
    }

    while let Some(block_id) = block_worklist.pop() {
        if !visited_blocks.insert(block_id) {
            continue;
        }
        let block = cfg.get_block(block_id);
        let found = match block.lab_instructions.len().checked_sub(1) {
            Some(last_pos) => scan_block_backward(cfg, res, expr, block_id, last_pos, &mut evals),
            None => false,
        };
        if !found {
            block_worklist.extend(block.preds.iter().copied());
        }
    }

    evals
}

/// Scans `block_id` backward from `start_pos` (inclusive) down to `0`.
/// Returns `true` if a non-redundant evaluation of `expr` was found.
fn scan_block_backward(
    cfg: &Cfg,
    res: &AnalysisResults<AvailableExpressionsAnalysis>,
    expr: &Expr,
    block_id: usize,
    start_pos: usize,
    evals: &mut HashSet<InstrLoc>,
) -> bool {
    let block = cfg.get_block(block_id);
    for pos in (0..=start_pos).rev() {
        let (instr_id, instr) = &block.lab_instructions[pos];
        if Expr::from_instr(instr).as_ref() == Some(expr)
            && !res.instr_in(block_id, *instr_id).contains(expr)
            && res.instr_out(block_id, *instr_id).contains(expr)
        {
            evals.insert((block_id, pos));
            return true;
        }
    }
    false
}

/// Partitions `(redundant_loc, reaching_evals)` pairs into connected components
/// so that any evaluations sharing a redundant site (or redundant sites sharing
/// an evaluation) share a single `cse.k` temporary.
fn connected_components(
    items: &[(InstrLoc, HashSet<InstrLoc>)],
) -> Vec<(Vec<InstrLoc>, Vec<InstrLoc>)> {
    let mut eval_to_rs: HashMap<InstrLoc, Vec<usize>> = HashMap::new();
    for (idx, (_, evals)) in items.iter().enumerate() {
        for &ev in evals {
            eval_to_rs.entry(ev).or_default().push(idx);
        }
    }

    let mut visited_r = vec![false; items.len()];
    let mut components = Vec::new();
    for start in 0..items.len() {
        if visited_r[start] {
            continue;
        }
        visited_r[start] = true;
        let mut comp_rs = Vec::new();
        let mut comp_evals_set = HashSet::new();
        let mut comp_evals = Vec::new();
        let mut queue = VecDeque::from([start]);

        while let Some(r_idx) = queue.pop_front() {
            comp_rs.push(items[r_idx].0);
            let mut sorted_evals: Vec<InstrLoc> = items[r_idx].1.iter().copied().collect();
            sorted_evals.sort_unstable();
            for ev in sorted_evals {
                if comp_evals_set.insert(ev) {
                    comp_evals.push(ev);
                    if let Some(neighbors) = eval_to_rs.get(&ev) {
                        for &next_r in neighbors {
                            if !visited_r[next_r] {
                                visited_r[next_r] = true;
                                queue.push_back(next_r);
                            }
                        }
                    }
                }
            }
        }
        components.push((comp_rs, comp_evals));
    }
    components
}

fn collect_used_names(cfg: &Cfg) -> HashSet<String> {
    cfg.locals
        .iter()
        .map(|(name, _)| name.clone())
        .chain(cfg.params.iter().cloned())
        .chain(cfg.globals.keys().cloned())
        .collect()
}

fn alloc_cse_temp(
    cfg: &mut Cfg,
    wt: &wtac_ast::WType,
    used_names: &mut HashSet<String>,
    next_idx: &mut usize,
) -> String {
    loop {
        let candidate = format!("cse.{}", *next_idx);
        *next_idx += 1;
        if used_names.insert(candidate.clone()) {
            cfg.locals.push((candidate.clone(), wt.clone()));
            return candidate;
        }
    }
}

fn rewrite_eval_instr(instr: &Instruction, cse_name: &str) -> (Instruction, Instruction) {
    let cse_var = wtac_ast::Value::Var(cse_name.to_string());
    match instr {
        Instruction::Binary {
            op,
            src1,
            src2,
            dst,
            t,
        } => (
            Instruction::Binary {
                op: op.clone(),
                src1: src1.clone(),
                src2: src2.clone(),
                dst: cse_var.clone(),
                t: t.clone(),
            },
            Instruction::Copy {
                src: cse_var,
                dst: dst.clone(),
                t: t.clone(),
            },
        ),
        Instruction::Unary { op, src, dst, t } => (
            Instruction::Unary {
                op: op.clone(),
                src: src.clone(),
                dst: cse_var.clone(),
                t: t.clone(),
            },
            Instruction::Copy {
                src: cse_var,
                dst: dst.clone(),
                t: t.clone(),
            },
        ),
        _ => unreachable!("only Binary and Unary instructions produce Expr"),
    }
}

fn rewrite_redundant_instr(instr: &Instruction, cse_name: &str) -> Instruction {
    let cse_var = wtac_ast::Value::Var(cse_name.to_string());
    match instr {
        Instruction::Binary { dst, t, .. } | Instruction::Unary { dst, t, .. } => {
            Instruction::Copy {
                src: cse_var,
                dst: dst.clone(),
                t: t.clone(),
            }
        }
        _ => unreachable!("only Binary and Unary instructions produce Expr"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emitter::Emitter;
    use crate::opt::optimizer;
    use crate::opt::solver::Solver;
    use crate::resolver::Resolver;
    use crate::setting::Pipeline;
    use crate::typecheck::Typechecker;
    use crate::wtac::wtac_ast::{BinaryOp, TopLevel, UnaryOp, Value, WType};
    use crate::wtac::wtac_gen::WtacGen;

    fn var(name: &str) -> Value {
        Value::Var(name.to_string())
    }

    fn imm(v: i64) -> Value {
        Value::Imm(v, WType::I64)
    }

    fn bin(op: BinaryOp, src1: Value, src2: Value, dst: &str) -> Instruction {
        Instruction::Binary {
            op,
            src1,
            src2,
            dst: var(dst),
            t: WType::I64,
        }
    }

    fn copy(src: Value, dst: &str) -> Instruction {
        Instruction::Copy {
            src,
            dst: var(dst),
            t: WType::I64,
        }
    }

    fn run_cse(cfg: &mut Cfg) -> bool {
        let ana = AvailableExpressionsAnalysis::new(cfg);
        let mut solver = Solver::new(cfg, ana);
        solver.solve();
        let res = solver.into_results();
        let changed = cse(cfg, &res);
        assert!(cfg.validate().is_ok(), "CFG invalid after CSE");
        changed
    }

    fn count_binary_instrs(cfg: &Cfg) -> usize {
        cfg.blocks
            .values()
            .flat_map(|b| b.lab_instructions.iter())
            .filter(|(_, i)| matches!(i, Instruction::Binary { .. }))
            .count()
    }

    fn all_instrs_in_entry_chain(cfg: &Cfg) -> Vec<Instruction> {
        let mut out = Vec::new();
        for id in cfg.reverse_postorder() {
            out.extend(cfg.get_block(id).owned_instructions());
        }
        out
    }

    #[test]
    fn straight_line_commutative_and_chain() {
        let body = vec![
            bin(BinaryOp::Add, var("a"), var("b"), "x"),
            bin(BinaryOp::Add, var("b"), var("a"), "y"),
            bin(BinaryOp::Add, var("a"), var("b"), "z"),
            Instruction::Return(Some(var("z"))),
        ];
        let locals = vec![
            ("x".into(), WType::I64),
            ("y".into(), WType::I64),
            ("z".into(), WType::I64),
        ];
        let mut cfg = Cfg::new("f".into(), &["a".into(), "b".into()], &body, locals, &[]);

        assert!(run_cse(&mut cfg));
        assert_eq!(count_binary_instrs(&cfg), 1);
        assert!(cfg.locals.iter().any(|(n, t)| n == "cse.0" && *t == WType::I64));

        let instrs = all_instrs_in_entry_chain(&cfg);
        assert!(matches!(
            &instrs[0],
            Instruction::Binary { op: BinaryOp::Add, dst: Value::Var(d), .. } if d == "cse.0"
        ));
        assert!(matches!(
            &instrs[1],
            Instruction::Copy { src: Value::Var(s), dst: Value::Var(d), .. }
            if s == "cse.0" && d == "x"
        ));
        assert!(matches!(
            &instrs[2],
            Instruction::Copy { src: Value::Var(s), dst: Value::Var(d), .. }
            if s == "cse.0" && d == "y"
        ));
        assert!(matches!(
            &instrs[3],
            Instruction::Copy { src: Value::Var(s), dst: Value::Var(d), .. }
            if s == "cse.0" && d == "z"
        ));

        // Second pass must be a no-op (fixpoint stability).
        assert!(!run_cse(&mut cfg));
    }

    #[test]
    fn destination_reassigned_before_redundant_eval() {
        let body = vec![
            bin(BinaryOp::Mult, var("a"), var("b"), "x"),
            copy(imm(99), "x"),
            bin(BinaryOp::Mult, var("a"), var("b"), "y"),
            Instruction::Return(Some(var("y"))),
        ];
        let locals = vec![("x".into(), WType::I64), ("y".into(), WType::I64)];
        let mut cfg = Cfg::new("f".into(), &["a".into(), "b".into()], &body, locals, &[]);

        assert!(run_cse(&mut cfg));
        assert_eq!(count_binary_instrs(&cfg), 1);
        let instrs = all_instrs_in_entry_chain(&cfg);
        assert!(matches!(
            &instrs[3],
            Instruction::Copy { src: Value::Var(s), dst: Value::Var(d), .. }
            if s == "cse.0" && d == "y"
        ));
    }

    #[test]
    fn disjoint_occurrences_after_kill_get_distinct_temps() {
        let body = vec![
            bin(BinaryOp::Add, var("a"), var("b"), "x"),
            bin(BinaryOp::Add, var("a"), var("b"), "y"),
            copy(imm(10), "a"),
            bin(BinaryOp::Add, var("a"), var("b"), "z"),
            bin(BinaryOp::Add, var("a"), var("b"), "w"),
            Instruction::Return(Some(var("w"))),
        ];
        let locals = vec![
            ("x".into(), WType::I64),
            ("y".into(), WType::I64),
            ("z".into(), WType::I64),
            ("w".into(), WType::I64),
        ];
        let mut cfg = Cfg::new("f".into(), &["a".into(), "b".into()], &body, locals, &[]);

        assert!(run_cse(&mut cfg));
        assert_eq!(count_binary_instrs(&cfg), 2);
        assert!(cfg.locals.iter().any(|(n, _)| n == "cse.0"));
        assert!(cfg.locals.iter().any(|(n, _)| n == "cse.1"));
        assert!(!run_cse(&mut cfg));
    }

    #[test]
    fn self_modifying_expr_is_not_eliminated() {
        let body = vec![
            bin(BinaryOp::Add, var("x"), imm(1), "x"),
            bin(BinaryOp::Add, var("x"), imm(1), "y"),
            Instruction::Return(Some(var("y"))),
        ];
        let locals = vec![("x".into(), WType::I64), ("y".into(), WType::I64)];
        let mut cfg = Cfg::new("f".into(), &[], &body, locals, &[]);

        assert!(!run_cse(&mut cfg));
        assert_eq!(count_binary_instrs(&cfg), 2);
    }

    #[test]
    fn diamond_both_branches_share_one_temp() {
        let body = vec![Instruction::Block {
            label: "if_end.1".into(),
            body: vec![
                Instruction::Block {
                    label: "if_else.1".into(),
                    body: vec![
                        Instruction::BrIf {
                            cond: var("cond"),
                            l: "if_else.1".into(),
                        },
                        bin(BinaryOp::Add, var("a"), var("b"), "x"),
                        Instruction::Br("if_end.1".into()),
                    ],
                },
                bin(BinaryOp::Add, var("a"), var("b"), "y"),
                Instruction::Br("if_end.1".into()),
            ],
        }];
        let mut body = body;
        body.push(bin(BinaryOp::Add, var("a"), var("b"), "z"));
        body.push(Instruction::Return(Some(var("z"))));

        let locals = vec![
            ("x".into(), WType::I64),
            ("y".into(), WType::I64),
            ("z".into(), WType::I64),
        ];
        let mut cfg = Cfg::new(
            "f".into(),
            &["cond".into(), "a".into(), "b".into()],
            &body,
            locals,
            &[],
        );

        assert!(run_cse(&mut cfg));
        // Both branch evaluations stay (1 binary each), post-merge evaluation is eliminated.
        assert_eq!(count_binary_instrs(&cfg), 2);
        assert_eq!(
            cfg.locals.iter().filter(|(n, _)| n.starts_with("cse.")).count(),
            1
        );
        assert!(!run_cse(&mut cfg));
    }

    #[test]
    fn loop_header_redundant_with_preheader_and_latch_recompute() {
        // Preheader: x = a + b
        // Header (while_loop.1): w = a + b (redundant); if cond == 0 break while_end.1
        // Latch: a = a + 1; y = a + b; br while_loop.1
        let body = vec![
            bin(BinaryOp::Add, var("a"), var("b"), "x"),
            Instruction::Block {
                label: "while_end.1".into(),
                body: vec![Instruction::Loop {
                    label: "while_loop.1".into(),
                    body: vec![
                        bin(BinaryOp::Add, var("a"), var("b"), "w"),
                        Instruction::Unary {
                            op: UnaryOp::Not,
                            src: var("cond"),
                            dst: var("t"),
                            t: WType::I32,
                        },
                        Instruction::BrIf {
                            cond: var("t"),
                            l: "while_end.1".into(),
                        },
                        bin(BinaryOp::Add, var("a"), imm(1), "a"),
                        bin(BinaryOp::Add, var("a"), var("b"), "y"),
                        Instruction::Br("while_loop.1".into()),
                    ],
                }],
            },
            Instruction::Return(Some(var("w"))),
        ];
        let locals = vec![
            ("x".into(), WType::I64),
            ("w".into(), WType::I64),
            ("y".into(), WType::I64),
            ("t".into(), WType::I32),
        ];
        let mut cfg = Cfg::new(
            "f".into(),
            &["cond".into(), "a".into(), "b".into()],
            &body,
            locals,
            &[],
        );

        assert!(run_cse(&mut cfg));
        // `w = a + b` in header eliminated; `x = a + b`, `a = a + 1`, `y = a + b` remain.
        assert_eq!(count_binary_instrs(&cfg), 3);
        assert_eq!(
            cfg.locals.iter().filter(|(n, _)| n.starts_with("cse.")).count(),
            1
        );
        assert!(!run_cse(&mut cfg));
    }

    #[test]
    fn fresh_temp_avoids_existing_cse_locals() {
        let body = vec![
            bin(BinaryOp::Add, var("a"), var("b"), "x"),
            bin(BinaryOp::Add, var("a"), var("b"), "y"),
            Instruction::Return(Some(var("y"))),
        ];
        let locals = vec![
            ("cse.0".into(), WType::I64),
            ("x".into(), WType::I64),
            ("y".into(), WType::I64),
        ];
        let mut cfg = Cfg::new("f".into(), &["a".into(), "b".into()], &body, locals, &[]);

        assert!(run_cse(&mut cfg));
        assert!(cfg.locals.iter().any(|(n, _)| n == "cse.1"));
        assert_eq!(
            cfg.locals.iter().filter(|(n, _)| n == "cse.0").count(),
            1
        );
    }

    #[test]
    fn full_pipeline_with_cse_emits_valid_wat_and_reduces_ops() {
        let src = "\
f(a: int, b: int, c: bool) : int {
    x : int = a + b
    x = 99
    if (c) {
        y : int = b + a
        return y
    } else {
        z : int = a + b
        return z
    }
}
";
        let lexer = crate::lexer::Lexer::new(src);
        let mut parser = crate::parser::Parser::new(lexer);
        let mut ast = parser.parse().expect("parse failed");
        Resolver::new().resolve(&mut ast).expect("resolve failed");
        let mut tc = Typechecker::new();
        tc.typecheck(&ast).expect("typecheck failed");
        let prog = WtacGen::new(tc).generate(ast);

        let count_bins = |p: &wtac_ast::Program| -> usize {
            fn count_slice(instrs: &[Instruction]) -> usize {
                instrs
                    .iter()
                    .map(|i| match i {
                        Instruction::Binary { .. } => 1,
                        Instruction::Block { body, .. } | Instruction::Loop { body, .. } => {
                            count_slice(body)
                        }
                        _ => 0,
                    })
                    .sum()
            }
            p.decls
                .iter()
                .map(|d| match d {
                    TopLevel::Function { body, .. } => count_slice(body),
                    TopLevel::Data { .. } => 0,
                })
                .sum()
        };

        let before_bins = count_bins(&prog);
        let opt_prog = optimizer::optmize(
            prog,
            false,
            std::path::Path::new("/tmp/cse_test"),
            &Pipeline::default_full(),
            None,
        );
        let after_bins = count_bins(&opt_prog);
        assert!(
            after_bins < before_bins,
            "expected CSE to reduce binary ops: before={before_bins}, after={after_bins}"
        );

        let mut out = Vec::new();
        Emitter::new(&mut out).emit(opt_prog).expect("emit failed");
        let wat_str = String::from_utf8(out).unwrap();
        wat::parse_str(&wat_str).expect("emitted WAT should validate");
    }
}
