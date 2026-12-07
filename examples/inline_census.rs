//! Counts what marking gates by adjacent operands does to one CNF.
//!
//! `inline_census CNF [scc]`: unit propagation (and with `scc`, then
//! substitution of the binary equivalences and unit propagation again), then the
//! marks; prints a header and one tab-separated row on stdout, and the first
//! pairs found not adjacent on stderr.

use std::io::BufReader;
use std::time::Instant;

use vitri::cnf::CnfFormula;
use vitri::preprocess::{inline_marks, propagate_units, substitute_equivalences};

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: inline_census CNF [scc]");
    let scc = std::env::args().nth(2).as_deref() == Some("scc");
    let file = std::fs::File::open(&path).expect("open CNF");
    let (formula, _) = CnfFormula::from_dimacs(BufReader::new(file)).expect("parse CNF");
    let t0 = Instant::now();
    let (mut clauses, mut forced) = propagate_units(formula.clauses(), formula.num_vars());
    if scc {
        let substituted = substitute_equivalences(clauses, formula.num_vars());
        let (again, more) = propagate_units(&substituted, formula.num_vars());
        clauses = again;
        forced.extend(more);
    }
    let up_s = t0.elapsed().as_secs_f64();
    let t1 = Instant::now();
    let m = inline_marks(&clauses, formula.num_vars());
    let pass_s = t1.elapsed().as_secs_f64();
    for (a, b) in &m.refused_pairs {
        eprintln!("refused {} {}", a.to_dimacs(), b.to_dimacs());
    }
    let left = m.variables - m.marked.len() - m.dropped;
    println!(
        "#vars\tclauses\tforced\tdefinitions\tmarked\tdropped\tkept\tleft\treaders_with_gate\trewritten\
         \theld\tclausal_outside_held\tlargest_before\tlargest_after\tadjacency_scans\tshrink_only\tup_s\tpass_s"
    );
    println!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{:.2}",
        m.variables,
        clauses.len(),
        forced.len(),
        m.definitions,
        m.marked.len(),
        m.dropped,
        m.kept,
        left,
        m.readers_with_gate,
        m.rewritten,
        m.held,
        m.clausal_outside_held,
        m.largest_before,
        m.largest_after,
        m.adjacency_scans,
        m.shrink_only,
        up_s,
        pass_s,
    );
}
