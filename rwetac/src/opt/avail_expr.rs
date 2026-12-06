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

use crate::opt::cfg::Cfg;
use crate::opt::liveness;
use crate::opt::solver::Analysis;
use crate::wtac::wtac_ast::{self, Instruction};
use std::collections::{HashMap, HashSet};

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
