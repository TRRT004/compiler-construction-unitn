# Assignment 3 — Available Expressions and CSE

This directory contains the deliverables for Assignment 3:
1. **`examples/`**: Eta programs showcasing Available Expressions analysis and Common Subexpression Elimination (CSE) — commutative canonicalization, overwritten destinations, diamond `if`/`else` joins, loops, self-overwriting instructions, and global invalidation across function calls.
2. **`src/main.rs` (`a3_cse`)**: Local runnable comparison harness that runs **both** the original class compiler (`A2/original_repo/rwetac`, falling back to `rwetac` without `cse` if the submodule is absent) and the Assignment 3 compiler (`rwetac --opt` and `--facts available`) on every `.eta` file in `examples/`. It prints:
   - WTAC instruction counts before and after optimization (`--count`),
   - the Available Expressions analysis facts (`--facts available`),
   - the optimized WTAC IR before vs. after CSE, and
   - the `wasmer` execution result of `main()` for both compiled modules, verifying semantic equivalence.

---

## Running the Comparison

From the repository root:

```bash
cargo run -p a3_cse
```

Or on specific `.eta` files:

```bash
cargo run -p a3_cse -- A3/examples/02_global_call_kill.eta
```

---

## Running Tests

To verify all examples in `A3/examples/` compile and produce identical `main()` results before and after CSE:

```bash
cargo test -p a3_cse
```

To run the `rwetac` unit and integration tests:

```bash
cargo test -p rwetac --lib
cargo test -p rwetac --test facts
```
