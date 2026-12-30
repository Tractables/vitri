//! The `.vtree` text format — the one the SDD library reads and writes.
//!
//! A vtree leaves this crate as text and comes back as text, so both
//! directions live together: what one writes the other has to accept.

use std::fmt::Write as _;

use rustc_hash::FxHashMap;

use crate::error::VitriError;

use super::{VarId, Vtree, VtreeIdx, VtreeNode};

/// Minimum variable-id ceiling [`Vtree::from_vtree_text`] allows in a sparse
/// file; larger files scale linearly with their declared node count.
const SPARSE_VAR_LIMIT_FLOOR: u64 = 1_000_000;
const SPARSE_VAR_NODE_FACTOR: u64 = 64;

impl Vtree {
    /// Parse the `.vtree` text format — the one the SDD library reads.
    ///
    /// Format: `vtree N` header, then N lines of `L <id> <var>` or `I <id> <left> <right>`.
    /// The last node listed is assumed to be the root. Lines starting with `c`
    /// are comments, as in the files the SDD library writes.
    ///
    /// # Errors
    ///
    /// [`VitriError::Input`] describing what is wrong with `s`: a missing or
    /// invalid header, a malformed node line, an unparseable id, a node id
    /// outside the range the header declares, fewer node lines than the header
    /// declares, a node id given twice, a leaf naming variable `0`, a variable
    /// carried by two leaves, a sparse leaf variable id past
    /// `max(1_000_000, 64 * N)`, or node lines that do not describe a single
    /// tree.
    pub fn from_vtree_text(s: &str) -> Result<Self, VitriError> {
        Self::parse_vtree_text(s).map_err(VitriError::input)
    }

    /// The parse itself, reporting a plain sentence. Private: the sentence
    /// becomes a [`VitriError`] at the one public entry point above.
    fn parse_vtree_text(s: &str) -> Result<Self, String> {
        let mut lines = s
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('c'));

        let header = lines.next().ok_or("empty vtree file")?;
        let n: usize = header
            .strip_prefix("vtree ")
            .ok_or("missing 'vtree N' header")?
            .trim()
            .parse()
            .map_err(|_| "invalid node count in header")?;
        if n == 0 {
            return Err("header declares 0 nodes; a vtree has at least one".to_string());
        }

        // Each node takes a line, so the header cannot declare more nodes than
        // there are lines; checked before the table is sized from it.
        let lines: Vec<&str> = lines.collect();
        if n > lines.len() {
            return Err(format!(
                "header declares {n} nodes; the file defines only {}",
                lines.len()
            ));
        }
        let max_var_allowed = (n as u64)
            .saturating_mul(SPARSE_VAR_NODE_FACTOR)
            .max(SPARSE_VAR_LIMIT_FLOOR)
            .min(u64::from(VarId::MAX));
        let mut nodes = vec![None; n];
        let mut num_vars: u32 = 0;
        let mut last_id = 0usize;
        // A vtree carries each variable on exactly one leaf. A file naming one
        // twice is caught here rather than left to the leaf-count assertion a
        // consumer of the tree eventually trips over.
        let mut leaf_of_var: FxHashMap<u32, usize> = FxHashMap::default();
        // Every id a node line names — the node's own, and an internal node's
        // two children — has to address a node the header declared.
        let check_id = |what: &str, id: usize| -> Result<(), String> {
            if id < n {
                Ok(())
            } else {
                Err(format!(
                    "{what} {id} is out of range for the {n} nodes the header declares"
                ))
            }
        };

        let check_new = |nodes: &[Option<VtreeNode>], id: usize| -> Result<(), String> {
            match nodes[id] {
                Some(_) => Err(format!("node id {id} is given twice")),
                None => Ok(()),
            }
        };

        for line in lines {
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts[0] {
                "L" => {
                    if parts.len() != 3 {
                        return Err(format!("bad leaf line: {}", line));
                    }
                    let id: usize = parts[1]
                        .parse()
                        .map_err(|_| format!("bad id: {}", parts[1]))?;
                    check_id("node id", id)?;
                    check_new(&nodes, id)?;
                    let var_number: u32 = parts[2]
                        .parse()
                        .map_err(|_| format!("bad var: {}", parts[2]))?;
                    let Some(var) = VarId::new(var_number) else {
                        return Err(format!(
                            "leaf {id} names variable {var_number}; vtree variables are 1-based and must be in 1..={}",
                            VarId::MAX
                        ));
                    };
                    if u64::from(var_number) > max_var_allowed {
                        return Err(format!(
                            "leaf {id} names variable {var_number}, which exceeds the limit \
                             {max_var_allowed} for a {n}-node vtree file"
                        ));
                    }
                    super::record_leaf(&mut leaf_of_var, var, id)?;
                    num_vars = num_vars.max(var_number);
                    nodes[id] = Some(VtreeNode::Leaf { var, parent: None });
                    last_id = id;
                }
                "I" => {
                    if parts.len() != 4 {
                        return Err(format!("bad internal line: {}", line));
                    }
                    let id: usize = parts[1]
                        .parse()
                        .map_err(|_| format!("bad id: {}", parts[1]))?;
                    check_id("node id", id)?;
                    check_new(&nodes, id)?;
                    let left: u32 = parts[2]
                        .parse()
                        .map_err(|_| format!("bad left: {}", parts[2]))?;
                    check_id("left child", left as usize)?;
                    let right: u32 = parts[3]
                        .parse()
                        .map_err(|_| format!("bad right: {}", parts[3]))?;
                    check_id("right child", right as usize)?;
                    nodes[id] = Some(VtreeNode::Internal {
                        left: VtreeIdx(left),
                        right: VtreeIdx(right),
                        parent: None,
                    });
                    last_id = id;
                }
                _ => return Err(format!("unknown line type: {}", line)),
            }
        }

        let nodes: Vec<VtreeNode> = nodes
            .into_iter()
            .enumerate()
            .map(|(i, n)| n.ok_or_else(|| format!("missing node {}", i)))
            .collect::<Result<_, _>>()?;

        let root = VtreeIdx(last_id as u32);
        verify_tree_reachability(&nodes, root)?;

        Ok(Self::from_nodes(nodes, root, num_vars))
    }

    /// Serialize this vtree in the `.vtree` text format — the one the SDD
    /// library reads.
    ///
    /// Nodes appear bottom-up (children before parents). The output can be
    /// loaded by SDD and TDD compilers such as PySDD (`Vtree.from_file(path)`)
    /// and tididi.
    ///
    /// The id printed for a node is its position in [`Vtree::bottomup`], which
    /// the format requires to precede its parent's. On a tree that has been
    /// rotated that position is no longer the node's index in this crate's node
    /// array, so a [`VtreeIdx`] does not survive the round trip; the tree does.
    ///
    /// This is a serialization format, not a canonical form. Every tree this
    /// crate *builds* is numbered by one bottom-up pass over its shape, so among
    /// freshly constructed trees equal text does mean equal tree — but a
    /// rotation renumbers only what it has to, and two trees equal under
    /// [`Vtree::same_tree`] can serialize differently once one of them has been
    /// rotated. Compare trees with `same_tree`.
    pub fn to_vtree_text(&self) -> String {
        let n = self.nodes.len();
        let mut out = format!("vtree {n}\n");
        for idx in self.bottomup() {
            let id = self.topo_pos[idx.idx()];
            match self.node(idx) {
                VtreeNode::Leaf { var, .. } => {
                    let _ = writeln!(out, "L {id} {}", var.get());
                }
                VtreeNode::Internal { left, right, .. } => {
                    let _ = writeln!(
                        out,
                        "I {id} {} {}",
                        self.topo_pos[left.idx()],
                        self.topo_pos[right.idx()]
                    );
                }
            }
        }
        out
    }
}

/// In-range ids alone still admit a cycle or a second component, either of
/// which the traversals below the parser would follow forever. Walk the child
/// edges once from the root: reaching every node exactly once is what makes
/// the node lines a tree.
fn verify_tree_reachability(nodes: &[VtreeNode], root: VtreeIdx) -> Result<(), String> {
    let n = nodes.len();
    let mut seen = vec![false; n];
    let mut stack = vec![root];
    seen[root.idx()] = true;
    let mut reached = 1usize;
    while let Some(idx) = stack.pop() {
        if let VtreeNode::Internal { left, right, .. } = nodes[idx.idx()] {
            for child in [left, right] {
                if seen[child.idx()] {
                    return Err(format!(
                        "node {} is reachable twice; the node lines are not a tree",
                        child.idx()
                    ));
                }
                seen[child.idx()] = true;
                reached += 1;
                stack.push(child);
            }
        }
    }
    if reached != n {
        return Err(format!(
            "{} of the {n} declared nodes are unreachable from the root",
            n - reached
        ));
    }
    Ok(())
}
