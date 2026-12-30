//! The environment boundary

use super::*;

/// One knob `docs/env.md` documents: a value its own table row names, a value
/// it cannot mean, whether the empty string is accepted as a valid value, and
/// the mode whose run reaches its reader.
///
/// `bad` is `None` for the knobs that refuse nothing — the tolerant budget
/// hint, and the two trace switches, whose vocabulary is open by design.
struct Knob {
    var: &'static str,
    good: &'static str,
    bad: Option<&'static str>,
    empty_ok: bool,
    mode: &'static str,
}

/// Every `VITRI_*` knob the documentation publishes. A knob added to that page
/// without a row here is caught by
/// [`every_documented_runtime_env_var_is_in_the_knobs_table`].
const KNOBS: &[Knob] = &[
    Knob {
        var: "VITRI_BUDGET_MS",
        good: "60000",
        bad: None,
        empty_ok: true,
        mode: "mc",
    },
    Knob {
        var: "VITRI_PORTFOLIO_SEED",
        good: "7",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_PORTFOLIO_TRACE",
        good: "1",
        bad: None,
        empty_ok: true,
        mode: "mc",
    },
    Knob {
        var: "VITRI_PORTFOLIO_SKIP",
        good: "force",
        bad: Some("not-a-value"),
        // Documented as leaving no catalog entry out.
        empty_ok: true,
        mode: "mc",
    },
    Knob {
        var: "VITRI_CONVERSION_TRACE",
        good: "1",
        bad: None,
        empty_ok: true,
        mode: "mc",
    },
    Knob {
        var: "VITRI_GOATD_REFINE_BUDGET_MS",
        good: "1000",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_GOATD_CANDIDATES",
        good: "2",
        bad: Some("0"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_GOATD_FINAL_POLISHING",
        good: "off",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_SCORE_AGG",
        good: "cost",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_SCORE_AGG_MARGIN",
        good: "none",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_SBVA",
        good: "auto",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_EFFORT",
        good: "lite",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_KEEP_OVERRUN",
        good: "on",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_PMC_ARJUN_ORACLE_MAX_VARS",
        good: "50000",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "pmc",
    },
    Knob {
        var: "VITRI_PWMC_ARJUN_ORACLE_MAX_VARS",
        good: "50000",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "pwmc",
    },
    Knob {
        var: "VITRI_ARJUN_SKIP_MONOTONE",
        good: "1",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_IMPLICATES_MS",
        good: "100",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_MODEL_ORDER_PERCENT",
        good: "0",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_EXPORT_LEARNED_CLAUSES",
        good: "1",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_NO_BVE",
        // Presence-only: being set at all turns the pass off, so what it
        // refuses is a value that reads as leaving it on.
        good: "1",
        bad: Some("0"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_BVE_GROW",
        good: "6",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_NO_ORACLE",
        good: "1",
        bad: Some("off"),
        empty_ok: false,
        mode: "mc",
    },
    Knob {
        var: "VITRI_ARJUN_SEED",
        good: "12345",
        bad: Some("not-a-value"),
        empty_ok: false,
        mode: "mc",
    },
];

/// The instance a knob's run is given. The two projected oracle caps are read
/// by the projected pre-pass, so only a projected run consults them.
fn instance_for(mode: &str) -> &'static str {
    match mode {
        "pmc" | "pwmc" => PROJECTED_WEIGHTED,
        _ => IRREDUCIBLE_5,
    }
}

/// Run the binary over an instance the knob's own mode reaches, with `var` set
/// to `value` and every other `VITRI_*` stripped.
fn run_under(t: &Scratch, knob: &Knob, tag: &str, value: &str) -> Run {
    let input = t.file(&format!("{}-{tag}.cnf", knob.var), instance_for(knob.mode));
    let out = t.out(&format!("{}-{tag}", knob.var));
    run_with_env(
        &[s(&input), "-o", s(&out), "--mode", knob.mode],
        &[(knob.var, value)],
    )
}

/// Every documented knob takes the value its own row names, and the run
/// completes — which is what makes the table a description of the binary
/// rather than of a reader nothing reaches.
#[test]
fn every_documented_knob_accepts_the_value_its_table_row_names() {
    let t = Scratch::new("knobaccept");
    for knob in KNOBS {
        run_under(&t, knob, "good", knob.good).exit(0);
    }
}

/// A value a strict knob cannot mean stops the run, exits 2, and names both the
/// variable and the value as it was actually set — never a silent fallback to
/// the default, which would be a weaker run nobody asked for.
#[test]
fn every_strict_knob_refuses_a_value_it_cannot_mean_and_exits_two() {
    let t = Scratch::new("knobreject");
    for knob in KNOBS {
        let Some(bad) = knob.bad else { continue };
        let r = run_under(&t, knob, "bad", bad).exit(2);
        r.assert_stderr(knob.var);
        r.assert_stderr(bad);
    }
}

/// The empty string counts as SET, not as unset: a variable exported with no
/// value is a value the knob cannot mean, and is reported rather than read as
/// absent — except where the empty list is a documented valid value
/// (`VITRI_PORTFOLIO_SKIP`), which exits 0.
#[test]
fn the_empty_string_counts_as_set_for_every_strict_knob() {
    let t = Scratch::new("knobempty");
    for knob in KNOBS {
        if knob.bad.is_none() {
            continue;
        }
        if knob.empty_ok {
            run_under(&t, knob, "empty", "").exit(0);
        } else {
            let r = run_under(&t, knob, "empty", "").exit(2);
            r.assert_stderr(knob.var);
        }
    }
}

/// `0` is how the millisecond knob spells "no cap" — a legal value that leaves
/// the run as it was, not a cap of nothing.
#[test]
fn zero_is_the_spelling_of_no_cap_on_the_millisecond_knob() {
    let t = Scratch::new("knobzero");
    let var = "VITRI_GOATD_REFINE_BUDGET_MS";
    let input = t.file(&format!("{var}.cnf"), IRREDUCIBLE_5);
    let out = t.out(var);
    run_with_env(&[s(&input), "-o", s(&out)], &[(var, "0")]).exit(0);
    assert!(
        out.join(VTREE_NAME).exists(),
        "{var}=0 must leave construction its time, not cap it to nothing",
    );
}

/// A presence-only switch turns its pass off by BEING SET, whatever it is set
/// to. So an off-looking value would do the opposite of what it says and is
/// refused, while anything else — including a word that means nothing in
/// particular — is obeyed.
#[test]
fn a_presence_only_switch_refuses_an_off_looking_value_and_obeys_any_other() {
    let t = Scratch::new("presenceonly");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    for var in ["VITRI_ARJUN_NO_BVE", "VITRI_ARJUN_NO_ORACLE"] {
        for off in ["0", "off", "false", "FALSE"] {
            let r = run_with_env(
                &[s(&input), "-o", s(&t.out(&format!("{var}-{off}")))],
                &[(var, off)],
            )
            .exit(2);
            r.assert_stderr(var);
        }
        for on in ["1", "please"] {
            run_with_env(
                &[s(&input), "-o", s(&t.out(&format!("{var}-{on}")))],
                &[(var, on)],
            )
            .exit(0);
        }
    }
}

/// A value past the top of a knob's type, or below its bottom, is refused
/// rather than wrapped into something the reader can hold — which would be a
/// budget or a seed nobody asked for.
#[test]
fn a_value_out_of_range_for_its_type_is_refused_not_wrapped() {
    let t = Scratch::new("knobrange");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    for (var, value) in [
        ("VITRI_ARJUN_BVE_GROW", "2147483648"),
        ("VITRI_ARJUN_BVE_GROW", "-1"),
        ("VITRI_ARJUN_SEED", "-1"),
        ("VITRI_PORTFOLIO_SEED", "-1"),
    ] {
        let r = run_with_env(
            &[s(&input), "-o", s(&t.out(&format!("{var}{value}")))],
            &[(var, value)],
        )
        .exit(2);
        r.assert_stderr(var);
        r.assert_stderr(value);
    }
}

/// The environment holds bytes, and a knob set to bytes that are not text is
/// reported as a value the reader cannot use — not skipped as though the
/// variable were unset.
#[cfg(unix)]
#[test]
fn a_non_utf8_knob_value_is_reported_rather_than_ignored() {
    use std::os::unix::ffi::OsStrExt;
    let t = Scratch::new("knobbytes");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    let out = t.out("bundle");
    let value = OsStr::from_bytes(&[b'a', 0xff, b'z']);
    let r = run_with_raw_env(&[s(&input), "-o", s(&out)], &[("VITRI_ARJUN_SBVA", value)]).exit(2);
    r.assert_stderr("VITRI_ARJUN_SBVA");
    r.assert_stderr("UTF-8");
    assert!(
        !out.exists(),
        "nothing may be written when the environment stopped the run",
    );
}

/// The harvest leaves no file behind, so the count is how a run that asked for
/// it tells "the stage derived none" from "the request went nowhere". It rides
/// the library's diagnostic channel, which this binary opts into, so it lands
/// on stderr.
#[test]
fn the_binary_reports_how_many_learnt_clauses_it_harvested() {
    let t = Scratch::new("learntreport");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    let out = t.out("bundle");
    let r = run_with_env(
        &[s(&input), "-o", s(&out), "--mode", "mc"],
        &[("VITRI_ARJUN_EXPORT_LEARNED_CLAUSES", "1")],
    )
    .exit(0);
    r.assert_stderr("learnt clauses");
    assert!(
        !entries(&out).iter().any(|n| n.contains("learnt")),
        "the clauses are a hint for the process holding the bundle, not a file",
    );
}

/// Three Arjun knobs act only in the `mc` chain's Arjun stage, so asking for
/// one under any other mode, or with that stage switched off, is a mistake in
/// the invocation: exit 2, naming the variable and what it needs.
#[test]
fn an_mc_only_arjun_knob_asked_of_another_mode_is_refused_at_the_command_line() {
    let t = Scratch::new("mconlyrefused");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    for var in [
        "VITRI_ARJUN_EXPORT_LEARNED_CLAUSES",
        "VITRI_ARJUN_SKIP_MONOTONE",
        "VITRI_ARJUN_KEEP_OVERRUN",
    ] {
        for mode in ["wmc", "compile"] {
            let out = t.out(&format!("{var}-{mode}"));
            let r =
                run_with_env(&[s(&input), "-o", s(&out), "--mode", mode], &[(var, "1")]).exit(2);
            r.assert_stderr(var);
            r.assert_stderr("preprocess under mc");
            assert!(
                !out.exists(),
                "nothing may be written when the request was refused",
            );
        }

        let out = t.out(&format!("{var}-stage-off"));
        let r = run_with_env(
            &[s(&input), "-o", s(&out), "--mode", "mc", "--no-arjun"],
            &[(var, "1")],
        )
        .exit(2);
        r.assert_stderr(var);
        r.assert_stderr("--no-arjun");
    }
}

/// A malformed `VITRI_*` variable stops the run before any work, exits 2, and
/// names the variable and the form it wants.
///
/// Both constructors the binary starts from are covered: the preprocessing knobs
/// ([`vitri::config::RunConfig::from_env_defaults`]) and the construction
/// knobs ([`vitri::decompose::SelectionCtx::with_env_defaults`]). The `--help`
/// pointer is deliberately absent — the usage text describes flags, not
/// variables — and `docs/env.md`, which does describe them, is named instead.
#[test]
fn a_malformed_knob_stops_the_run_before_any_work() {
    let t = Scratch::new("badenv");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    for var in ["VITRI_ARJUN_SBVA", "VITRI_PORTFOLIO_SEED"] {
        let out = t.out(&format!("bundle-{var}"));
        let r = run_with_env(&[s(&input), "-o", s(&out)], &[(var, "not-a-value")]).exit(2);
        r.assert_stderr("environment variable");
        r.assert_stderr(var);
        r.assert_stderr("not-a-value");
        r.assert_stderr("docs/env.md");
        assert!(
            !r.stderr.contains("--help"),
            "the usage text does not document variables:\n{}",
            r.stderr,
        );
        assert!(
            !out.exists(),
            "nothing may be written when the environment stopped the run",
        );
    }
}

/// `--help` answers whatever the environment holds.
///
/// It is the one command a confused user reaches for, and a stale export in
/// their shell must not be what disables it: the argument loop reads no
/// variable, so the usage text is printed and the process exits 0 before the
/// value that would have stopped the run is ever looked at.
#[test]
fn help_answers_under_a_malformed_knob() {
    let r = run_with_env(&["--help"], &[("VITRI_ARJUN_SBVA", "bogus")]).exit(0);
    r.assert_stdout("USAGE:");
    assert!(r.stderr.is_empty(), "help belongs on stdout: {}", r.stderr);
}

/// `VITRI_ARJUN_BVE_GROW` is parsed both on the Rust boundary (which trims
/// surrounding whitespace) and inside the C++ Arjun shim. Trailing whitespace
/// must be accepted on both sides rather than failing the heavy stage.
#[test]
fn bve_grow_with_trailing_whitespace_is_accepted_by_the_arjun_shim() {
    let t = Scratch::new("bvegrowspace");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    for (tag, val) in [("trailing", "5 "), ("both", " 5 \t")] {
        let out = t.out(tag);
        let r = run_with_env(
            &[s(&input), "-o", s(&out), "--mode", "mc"],
            &[
                ("VITRI_ARJUN_BVE_GROW", val),
                ("VITRI_ARJUN_EXPORT_LEARNED_CLAUSES", "1"),
            ],
        )
        .exit(0);
        r.assert_stderr("learnt clauses");
        assert!(
            !r.stderr.contains("heavy stage failed"),
            "VITRI_ARJUN_BVE_GROW={val:?} failed the Arjun shim:\n{}",
            r.stderr,
        );
    }
}

/// The documented exception to that rule: `VITRI_BUDGET_MS` is a FALLBACK
/// under a budget the caller may set instead, and a hint it cannot parse
/// leaves the run unbounded exactly as an unset variable does. It is the one
/// knob that is resolved where it is consumed rather than at the boundary, so
/// it is also the one that stays tolerant.
#[test]
fn the_budget_hint_is_the_one_tolerant_knob() {
    let t = Scratch::new("walltolerant");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    let out = t.out("bundle");
    run_with_env(
        &[s(&input), "-o", s(&out)],
        &[("VITRI_BUDGET_MS", "not-a-number")],
    )
    .exit(0);
    assert!(out.join(PREPROCESS_RECORD_NAME).exists());
}

/// `VITRI_SCORE_AGG_MARGIN` narrows the ranker's field, so setting it under
/// `VITRI_SCORE_AGG=cost` (where no ranker runs) is refused at the command
/// line and names both variables.
#[test]
fn setting_the_ranker_margin_under_cost_only_is_refused() {
    let t = Scratch::new("margincost");
    let input = t.file("in.cnf", IRREDUCIBLE_5);
    for margin in ["5", "none"] {
        let out = t.out(&format!("bundle-{margin}"));
        let r = run_with_env(
            &[s(&input), "-o", s(&out), "--mode", "mc"],
            &[
                ("VITRI_SCORE_AGG", "cost"),
                ("VITRI_SCORE_AGG_MARGIN", margin),
            ],
        )
        .exit(2);
        r.assert_stderr("VITRI_SCORE_AGG_MARGIN");
        r.assert_stderr("VITRI_SCORE_AGG");
        assert!(
            !out.exists(),
            "nothing may be written when the environment stopped the run",
        );
    }
}

/// `docs/env.md` and [`KNOBS`] list the exact same set of `VITRI_*` runtime
/// environment variables, with no duplicates.
#[test]
fn every_documented_runtime_env_var_is_in_the_knobs_table() {
    use std::collections::BTreeSet;

    // Compiled in rather than read from the working tree: `docs/*.md` ships
    // inside the package, so a released copy is held to its own CLI table too.
    let doc = include_str!("../../docs/env.md");
    let mut documented = BTreeSet::new();
    let mut rest = doc;
    while let Some(pos) = rest.find("VITRI_") {
        let after = &rest[pos + "VITRI_".len()..];
        let len = after
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        if len > 0 {
            documented.insert(&rest[pos..pos + "VITRI_".len() + len]);
        }
        rest = &after[len..];
    }

    let mut tested = BTreeSet::new();
    for knob in KNOBS {
        assert!(
            tested.insert(knob.var),
            "duplicate entry {} in KNOBS",
            knob.var,
        );
    }
    assert_eq!(
        tested, documented,
        "KNOBS in tests/cli/env.rs drifted from docs/env.md",
    );
}
