"""The Python surface of vitri: settings, results, files and errors."""

import ast
import inspect
import os
import pathlib
import subprocess
import sys

import pytest

import vitri
from cnfs import EXAMPLE, FULLY_RESOLVED, IRREDUCIBLE, MALFORMED, REFUTED, TWO_COMPONENTS

STUB = pathlib.Path(__file__).resolve().parent.parent / "vitri.pyi"

ERROR_KINDS = {
    "ConfigError",
    "SpecError",
    "EnvError",
    "InputError",
    "MismatchError",
    "ConstructionError",
    "IoError",
}


def test_the_module_exports_prepare_its_result_and_one_error_class_per_kind():
    assert set(vitri.__all__) == ERROR_KINDS | {
        "VitriError",
        "Result",
        "__version__",
        "capabilities",
        "prepare",
    }
    assert issubclass(vitri.VitriError, Exception)
    for name in ERROR_KINDS:
        assert issubclass(getattr(vitri, name), vitri.VitriError)


def test_the_package_version_is_the_library_version():
    assert vitri.__version__ == vitri.capabilities()["vitri_version"]


def test_the_keywords_of_prepare_are_the_request_keys():
    parameters = inspect.signature(vitri.prepare).parameters.values()
    keywords = {p.name for p in parameters if p.kind is inspect.Parameter.KEYWORD_ONLY}
    assert keywords == set(vitri.capabilities()["request_keys"]) - {"format"}


def test_the_stub_declares_what_the_module_exports():
    """The stub is written by hand, so this is what keeps it honest: the same
    names at the top level, the same keywords of `prepare`, the same members
    of `Result`."""
    stub = ast.parse(STUB.read_text(encoding="utf-8"), str(STUB))
    declared = {}
    for node in stub.body:
        if isinstance(node, (ast.ClassDef, ast.FunctionDef)):
            declared[node.name] = node
        elif isinstance(node, ast.AnnAssign):
            declared[node.target.id] = node
    assert set(declared) == set(vitri.__all__)

    parameters = inspect.signature(vitri.prepare).parameters.values()
    assert [a.arg for a in declared["prepare"].args.kwonlyargs] == [
        p.name for p in parameters if p.kind is inspect.Parameter.KEYWORD_ONLY
    ]

    members = {node.name for node in declared["Result"].body if isinstance(node, ast.FunctionDef)}
    assert members == {name for name in dir(vitri.Result) if not name.startswith("_")}


def test_a_built_run_returns_its_summary_and_every_file():
    result = vitri.prepare(TWO_COMPONENTS, mode="compile", vtree="minfill-primal")
    summary = result.summary
    files = result.files
    assert result.status == summary["status"] == "built"
    assert summary["format"] == vitri.capabilities()["result_format"]
    assert list(files) == summary["files"]
    assert result.reduced_cnf == files["reduced.cnf"].decode()
    assert result.vtree == files["vtree.vtree"].decode()
    assert summary["vtree"]["leaves"] == summary["reduced"]["variables"]
    assert summary["request"]["vtree"] == "minfill-primal"
    assert any(path.startswith("components/") for path in files)


def test_text_and_bytes_give_the_same_bundle():
    text = vitri.prepare(EXAMPLE.decode(), vtree="minfill-primal")
    raw = vitri.prepare(EXAMPLE, vtree="minfill-primal")
    assert text.files == raw.files


def test_settings_left_out_take_the_library_defaults():
    request = vitri.prepare(EXAMPLE).summary["request"]
    assert request["vtree"] == vitri.capabilities()["default_vtree"]
    assert request["budget_ms"] is None
    assert request["dot"] is False


def test_every_component_policy_the_capabilities_list_is_accepted():
    for policy in vitri.capabilities()["components"]:
        result = vitri.prepare(
            TWO_COMPONENTS, mode="compile", vtree="minfill-primal", components=policy
        )
        assert result.summary["request"]["components"] == policy


def test_dot_adds_a_graphviz_file_for_every_vtree():
    plain = vitri.prepare(TWO_COMPONENTS, mode="compile", vtree="minfill-primal").files
    drawn = vitri.prepare(TWO_COMPONENTS, mode="compile", vtree="minfill-primal", dot=True).files
    vtrees = [path for path in plain if path.endswith(".vtree")]
    dots = [path for path in drawn if path.endswith(".dot")]
    assert len(dots) == len(vtrees) > 0
    assert set(drawn) - set(dots) == set(plain)


@pytest.mark.parametrize(
    ("dimacs", "status"),
    [(REFUTED, "refuted"), (FULLY_RESOLVED, "fully_resolved")],
    ids=["refuted", "fully_resolved"],
)
def test_a_formula_preprocessing_settles_has_no_vtree(dimacs, status):
    result = vitri.prepare(dimacs)
    assert result.status == status
    assert result.vtree is None
    assert result.summary["vtree"] is None
    assert list(result.files) == ["reduced.cnf", "preprocess.json"]


def test_write_puts_every_file_under_the_directory(tmp_path):
    result = vitri.prepare(TWO_COMPONENTS, mode="compile", vtree="minfill-primal", dot=True)
    target = tmp_path / "new" / "bundle"
    result.write(target)
    written = {
        path.relative_to(target).as_posix(): path.read_bytes()
        for path in target.rglob("*")
        if path.is_file()
    }
    assert written == result.files


def test_write_over_a_file_raises_io_error_naming_the_path(tmp_path):
    blocker = tmp_path / "occupied"
    blocker.write_text("")
    result = vitri.prepare(EXAMPLE, vtree="minfill-primal")
    with pytest.raises(vitri.IoError, match="occupied"):
        result.write(blocker)


@pytest.mark.parametrize(
    ("settings", "error", "named"),
    [
        ({"mode": "count"}, vitri.ConfigError, "count"),
        ({"components": "both"}, vitri.ConfigError, "both"),
        ({"candidates": 0}, vitri.ConfigError, "candidates"),
        ({"candidates": -2}, vitri.ConfigError, "candidates"),
        ({"budget_ms": -1}, vitri.ConfigError, "budget_ms"),
        ({"budget_ms": 2**70}, vitri.ConfigError, "budget_ms"),
        ({"mode": "compile", "arjun": True}, vitri.ConfigError, "arjun"),
        ({"vtree": "no-such-construction"}, vitri.SpecError, "no-such-construction"),
    ],
    ids=[
        "mode",
        "components",
        "candidates-zero",
        "candidates-negative",
        "budget-negative",
        "budget-past-64-bits",
        "arjun-under-compile",
        "vtree",
    ],
)
def test_a_refused_setting_raises_its_error_kind_naming_the_value(settings, error, named):
    with pytest.raises(error) as raised:
        vitri.prepare(EXAMPLE, **settings)
    assert named in str(raised.value)


def test_every_stage_a_mode_lacks_is_refused_under_that_mode_either_way():
    refused = 0
    for mode, stages in vitri.capabilities()["mode_stages"].items():
        for stage, present in stages.items():
            if present:
                continue
            for on in (True, False):
                with pytest.raises(vitri.ConfigError, match=stage):
                    vitri.prepare(EXAMPLE, mode=mode, **{stage: on})
                refused += 1
    assert refused > 0


def test_dimacs_that_does_not_parse_raises_input_error():
    with pytest.raises(vitri.InputError):
        vitri.prepare(MALFORMED)


@pytest.mark.parametrize(
    ("args", "kwargs"),
    [
        ((EXAMPLE,), {"seed": 1}),
        ((EXAMPLE, "mc"), {}),
        ((123,), {}),
        ((EXAMPLE,), {"simplify": "yes"}),
        ((EXAMPLE,), {"budget_ms": "1000"}),
        ((EXAMPLE,), {"budget_ms": True}),
        ((EXAMPLE,), {"budget_ms": False}),
        ((EXAMPLE,), {"candidates": True}),
        ((EXAMPLE,), {"candidates": False}),
    ],
    ids=[
        "unknown-keyword",
        "positional-setting",
        "dimacs-int",
        "simplify-str",
        "budget-str",
        "budget-bool-true",
        "budget-bool-false",
        "candidates-bool-true",
        "candidates-bool-false",
    ],
)
def test_an_unknown_keyword_or_a_wrong_type_raises_type_error(args, kwargs):
    with pytest.raises(TypeError):
        vitri.prepare(*args, **kwargs)


def test_a_bad_value_in_a_variable_the_vendored_stack_reads_raises_env_error():
    script = (
        "import sys, vitri\n"
        "try:\n"
        "    vitri.prepare(sys.stdin.buffer.read())\n"
        "except vitri.EnvError as error:\n"
        "    print(error)\n"
        "    sys.exit(3)\n"
    )
    done = subprocess.run(
        [sys.executable, "-c", script],
        input=IRREDUCIBLE.encode(),
        env={**os.environ, "VITRI_ARJUN_NO_BVE": "0"},
        capture_output=True,
        timeout=600,
    )
    assert done.returncode == 3, done.stderr.decode()
    assert b"VITRI_ARJUN_NO_BVE" in done.stdout


def test_a_result_is_not_constructed_from_python():
    with pytest.raises(TypeError):
        vitri.Result()


def test_equivalent_cnf_retains_the_xor_and_original_variable_ids():
    result = vitri.prepare(
        "p cnf 2 2\n-1 -2 0\n1 2 0\n", mode="compile", equivalent_cnf=True,
    )
    assert result.summary["request"]["equivalent_cnf"] is True
    assert result.summary["reduced"]["variables"] == 2
    clauses = {
        tuple(sorted(map(int, line.split()[:-1])))
        for line in result.reduced_cnf.splitlines()
        if line and not line.startswith(("c", "p"))
    }
    assert clauses == {(-2, -1), (1, 2)}


def test_equivalent_cnf_requires_compile_mode():
    with pytest.raises(vitri.ConfigError, match="compile"):
        vitri.prepare(EXAMPLE, equivalent_cnf=True)


def test_an_unanswerable_construction_raises_construction_error():
    with pytest.raises(vitri.ConstructionError) as raised:
        vitri.prepare(
            "p cnf 2 1\n1 2 0\n",
            mode="compile",
            simplify=False,
            vtree="goatd-primal:candidate=7",
        )
    assert isinstance(raised.value, vitri.VitriError)
    assert "goatd-primal" in str(raised.value)
    assert "candidate 7" in str(raised.value)


def test_mismatch_error_is_a_distinct_vitri_error_subclass():
    """`vitri.prepare` constructs formula and vtree together, so `MismatchError`
    cannot be triggered by a valid `prepare` call; check its exception hierarchy
    here while the Rust unit test pins `ErrorKind::Mismatch` -> `MismatchError`."""
    assert issubclass(vitri.MismatchError, vitri.VitriError)
    for other in ERROR_KINDS - {"MismatchError"}:
        assert not issubclass(vitri.MismatchError, getattr(vitri, other))
    with pytest.raises(vitri.VitriError, match="different formulas") as raised:
        raise vitri.MismatchError("different formulas")
    assert type(raised.value) is vitri.MismatchError
