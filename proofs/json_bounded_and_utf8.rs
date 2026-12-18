//! Formal verification of bounded JSON tree generation size and UTF-8 character-boundary
//! cursor clamping.
//!
//! Models `crates/datjit-generator/src/primitive_gen.rs::generate_random_json`,
//! `crates/datjit-repl/src/completer.rs::CompletionEngine::complete`, and
//! `crates/datjit-output/src/sql_writer.rs::clamp_ident`.
//!
//! Proven properties:
//! 1. **Bounded JSON tree closed form**: for branching factor `<= 4`,
//!    `max_nodes(depth) == (4^(depth + 1) - 1) / 3` and `max_nodes(2) == 21`.
//! 2. **Structural tree termination & node bound**: every `JsonTree` with depth `<= d`
//!    and at most 4 children per node satisfies `node_count(t) <= max_nodes(d)`.
//! 3. **UTF-8 boundary clamping**: `clamp_utf8_boundary(bytes, pos)` ALWAYS terminates,
//!    returns `res <= pos && res <= bytes.len()`, satisfies `is_utf8_char_boundary(bytes, res)`,
//!    and is maximal (no strictly larger index `<= min(pos, bytes.len())` is a valid boundary).

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Part 1: Bounded JSON tree node-count theorem (max branching factor 4)
// ---------------------------------------------------------------------------

/// `4^k` as a natural number.
pub open spec fn pow4(k: nat) -> nat
    decreases k,
{
    if k == 0 {
        1
    } else {
        4 * pow4((k - 1) as nat)
    }
}

/// Maximum number of JSON nodes in a tree of depth `<= depth` with branching factor `<= 4`.
pub open spec fn max_nodes(depth: nat) -> nat
    decreases depth,
{
    if depth == 0 {
        1
    } else {
        1 + 4 * max_nodes((depth - 1) as nat)
    }
}

/// Closed-form geometric series theorem:
/// `3 * max_nodes(depth) == 4^(depth + 1) - 1`, i.e., `max_nodes(depth) == (4^(depth + 1) - 1) / 3`.
pub proof fn lemma_max_nodes_closed_form(depth: nat)
    ensures
        pow4(depth + 1) >= 1,
        3 * max_nodes(depth) == pow4(depth + 1) - 1,
        max_nodes(depth) == (pow4(depth + 1) - 1) / 3,
    decreases depth,
{
    if depth == 0 {
        assert(pow4(1) == 4);
        assert(max_nodes(0) == 1);
    } else {
        lemma_max_nodes_closed_form((depth - 1) as nat);
        assert(pow4(depth + 1) == 4 * pow4(depth));
        assert(3 * max_nodes(depth) == 3 + 4 * (3 * max_nodes((depth - 1) as nat)));
        assert(3 * max_nodes(depth) == pow4(depth + 1) - 1);
    }
}

/// Exact production bound for `primitive_gen.rs::generate_random_json(rng, 2)`:
/// `max_nodes(2) == 21` (`1 + 4 + 16 = 21`).
pub proof fn lemma_max_nodes_depth_2()
    ensures
        max_nodes(2) == 21,
{
    lemma_max_nodes_closed_form(2);
    assert(pow4(0) == 1);
    assert(pow4(1) == 4);
    assert(pow4(2) == 16);
    assert(pow4(3) == 64);
}

/// Abstract JSON tree model (leaf = scalar, node = map or array with children).
pub enum JsonTree {
    Leaf,
    Node(Seq<JsonTree>),
}

/// Total number of nodes in a sequence of JSON subtrees.
pub open spec fn forest_node_count(children: Seq<JsonTree>) -> nat
    decreases children,
{
    if children.len() == 0 {
        0
    } else {
        tree_node_count(children.last()) + forest_node_count(children.drop_last())
    }
}

/// Total number of nodes in a `JsonTree`.
pub open spec fn tree_node_count(t: JsonTree) -> nat
    decreases t,
{
    match t {
        JsonTree::Leaf => 1,
        JsonTree::Node(children) => 1 + forest_node_count(children),
    }
}

/// Inductive well-formedness: depth at most `depth` and branching factor at most `4`.
pub open spec fn tree_bounded(t: JsonTree, depth: nat) -> bool
    decreases depth,
{
    match t {
        JsonTree::Leaf => true,
        JsonTree::Node(children) => {
            depth > 0
            && children.len() <= 4
            && forall|i: int| 0 <= i < children.len() ==>
                tree_bounded(#[trigger] children[i], (depth - 1) as nat)
        },
    }
}

proof fn lemma_forest_bounded(children: Seq<JsonTree>, child_depth: nat)
    requires
        forall|i: int| 0 <= i < children.len() ==>
            tree_bounded(#[trigger] children[i], child_depth),
    ensures
        forest_node_count(children) <= children.len() * max_nodes(child_depth),
    decreases child_depth, children.len() + 1,
{
    if children.len() > 0 {
        let last = children.last();
        let init = children.drop_last();
        assert(last == children[children.len() - 1]);
        lemma_tree_nodes_bounded(last, child_depth);
        assert forall|i: int| 0 <= i < init.len() implies
            tree_bounded(#[trigger] init[i], child_depth)
        by {
            assert(init[i] == children[i]);
        };
        lemma_forest_bounded(init, child_depth);
        assert(children.len() * max_nodes(child_depth)
            == max_nodes(child_depth) + init.len() * max_nodes(child_depth))
            by (nonlinear_arith)
            requires children.len() == init.len() + 1;
    }
}

/// Structural tree node-count theorem: any JSON tree generated with max depth `depth`
/// and max branching factor `4` has at most `max_nodes(depth) == (4^(depth + 1) - 1) / 3` nodes!
pub proof fn lemma_tree_nodes_bounded(t: JsonTree, depth: nat)
    requires
        tree_bounded(t, depth),
    ensures
        tree_node_count(t) <= max_nodes(depth),
        tree_node_count(t) <= (pow4(depth + 1) - 1) / 3,
    decreases depth, 0nat,
{
    lemma_max_nodes_closed_form(depth);
    match t {
        JsonTree::Leaf => {
            if depth > 0 {
                // `max_nodes(depth) == 1 + 4 * max_nodes(depth - 1) >= 1`.
            }
        },
        JsonTree::Node(children) => {
            lemma_forest_bounded(children, (depth - 1) as nat);
            assert(children.len() * max_nodes((depth - 1) as nat)
                <= 4 * max_nodes((depth - 1) as nat))
                by (nonlinear_arith)
                requires children.len() <= 4;
        },
    }
}

// ---------------------------------------------------------------------------
// Part 2: UTF-8 character-boundary cursor clamping
// ---------------------------------------------------------------------------

/// Exact Rust `str::is_char_boundary(i)` predicate over a byte sequence:
/// `i` is a valid UTF-8 boundary iff `0 <= i <= bytes.len()` and either
/// `i == 0`, `i == bytes.len()`, or `bytes[i]` is NOT a UTF-8 continuation byte (`10xxxxxx`).
pub open spec fn is_utf8_char_boundary(bytes: Seq<u8>, i: int) -> bool {
    0 <= i <= bytes.len()
    && (i == 0 || i == bytes.len() || (bytes[i] & 0xC0u8) != 0x80u8)
}

fn check_utf8_boundary(bytes: &Vec<u8>, i: usize) -> (ok: bool)
    requires
        i <= bytes@.len(),
    ensures
        ok == is_utf8_char_boundary(bytes@, i as int),
{
    i == 0 || i == bytes.len() || (bytes[i] & 0xC0u8) != 0x80u8
}

/// Clamp arbitrary byte cursor `pos` down to the largest valid UTF-8 character boundary
/// `<= min(pos, bytes.len())`.
///
/// Mirrors both `datjit-repl/src/completer.rs::CompletionEngine::complete` and
/// `datjit-output/src/sql_writer.rs::clamp_ident`.
pub fn clamp_utf8_boundary(bytes: &Vec<u8>, pos: usize) -> (res: usize)
    ensures
        res <= pos,
        res <= bytes@.len(),
        is_utf8_char_boundary(bytes@, res as int),
        // Maximality: no valid boundary lies strictly between `res` and `min(pos, bytes.len())`:
        forall|k: int|
            res < k && k <= pos && k <= bytes@.len() ==> !is_utf8_char_boundary(bytes@, k),
{
    let cap = if pos < bytes.len() { pos } else { bytes.len() };
    let mut cut = cap;

    while cut > 0 && !check_utf8_boundary(bytes, cut)
        invariant
            0 <= cut <= cap,
            cap <= pos,
            cap <= bytes@.len(),
            cap as nat == (if pos < bytes@.len() { pos as nat } else { bytes@.len() }),
            forall|k: int| cut < k <= cap ==> !is_utf8_char_boundary(bytes@, k),
        decreases cut,
    {
        cut = cut - 1;
    }

    cut
}

} // verus!
