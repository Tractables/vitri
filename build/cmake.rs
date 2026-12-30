//! The one CMake build: Arjun, CryptoMiniSat, CadiBack and the CaDiCaL fork
//! they all link, configured and built into `OUT_DIR`.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::CXX_OPT_LEVEL;
use super::run::{arjun_pin, resolve_tool, run};
use super::toolchain::{EMSCRIPTEN_PREFIX, Libs, Toolchain};

/// Environment variables that change what CMake configures (GMP/MPFR search
/// paths and Emscripten SDK configuration). Every entry here is emitted via
/// `cargo:rerun-if-env-changed` and recorded in the `arjun-build` fingerprint
/// so switching prefixes or compilers invalidates any cached `CMakeCache.txt`.
pub(crate) const CACHE_ENV_VARS: &[&str] = &[
    EMSCRIPTEN_PREFIX,
    "PKG_CONFIG_PATH",
    "CPATH",
    "LIBRARY_PATH",
    "EM_CONFIG",
];

const FINGERPRINT_FILE: &str = ".vitri-cmake-fingerprint";

/// Format the inputs that bind a `CMakeCache.txt` to its source tree, target,
/// resolved compilers and search-path environment.
pub(crate) fn format_fingerprint(
    source_dir: &Path,
    target: &str,
    resolved_cc: &str,
    resolved_cxx: &str,
    env: &[(&str, Option<OsString>)],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "CMAKE_HOME_DIRECTORY={source_dir:?}");
    let _ = writeln!(out, "TARGET={target:?}");
    let _ = writeln!(out, "CC={resolved_cc:?}");
    let _ = writeln!(out, "CXX={resolved_cxx:?}");
    for (name, val) in env {
        let _ = writeln!(out, "ENV:{name}={val:?}");
    }
    out
}

/// Discard `build_dir` when its recorded fingerprint or cached
/// `CMAKE_HOME_DIRECTORY` disagrees with the current configure inputs.
///
/// Cargo can hand us an `OUT_DIR` a previous build already configured from a
/// different source path (`cargo package`/`cargo publish` build from
/// `target/package/<pkg>/` while reusing the target directory), or the user
/// can switch compilers or custom GMP prefixes in an existing `OUT_DIR`. The
/// directory is pure build output: dropping it costs a rebuild and prevents a
/// stale `CMakeCache.txt` from silently reusing old libraries or compilers.
pub(crate) fn prepare_build_dir(build_dir: &Path, source_dir: &Path, fingerprint: &str) {
    let fp_path = build_dir.join(FINGERPRINT_FILE);
    let cache = build_dir.join("CMakeCache.txt");
    let fp_matches = std::fs::read_to_string(&fp_path).ok().as_deref() == Some(fingerprint);
    let home_matches = match std::fs::read_to_string(&cache) {
        Ok(text) => text
            .lines()
            .filter_map(|l| l.strip_prefix("CMAKE_HOME_DIRECTORY:INTERNAL="))
            .any(|home| Path::new(home.trim()) == source_dir),
        Err(_) => true,
    };
    if !fp_matches || !home_matches {
        let _ = std::fs::remove_dir_all(build_dir);
    }
    std::fs::create_dir_all(build_dir).expect("create arjun build dir");
}

pub(crate) fn write_fingerprint(build_dir: &Path, fingerprint: &str) {
    std::fs::write(build_dir.join(FINGERPRINT_FILE), fingerprint).expect("write CMake fingerprint");
}

/// Configure and build the vendored CMake projects into `OUT_DIR`.
///
/// Three properties matter and are all enforced here, because a published
/// crate gets none of them for free:
/// * **offline** — `FETCHCONTENT_FULLY_DISCONNECTED=ON` plus an explicit
///   `FETCHCONTENT_SOURCE_DIR_<NAME>` per dependency. Upstream would clone
///   `GIT_TAG master`; with this, a missing override fails loudly instead of
///   quietly building something we never pinned.
/// * **out-of-source** — cargo gives a build script exactly one writable
///   directory, `OUT_DIR`. The crate source may be read-only.
/// * **MPL2-only Eigen** — SBVA bundles Eigen, which is MPL-2.0 with some
///   LGPL files. `EIGEN_MPL2_ONLY` turns including an LGPL header into a
///   compile error, so the licence property is enforced by the build.
pub(crate) fn build_vendored(out_dir: &Path, toolchain: &Toolchain) -> Libs {
    let vendor =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("vendor/arjun/upstream");
    assert!(
        vendor.join("arjun/CMakeLists.txt").exists(),
        "vendored Arjun sources missing at {} — the package is incomplete \
         (check the `include` allowlist in Cargo.toml).",
        vendor.display()
    );

    let source_dir = vendor.join("arjun");
    let build_dir = out_dir.join("arjun-build");
    let target = std::env::var("TARGET").unwrap_or_default();
    let env: Vec<(&str, Option<OsString>)> = CACHE_ENV_VARS
        .iter()
        .map(|&name| (name, std::env::var_os(name)))
        .collect();
    let fingerprint = format_fingerprint(
        &source_dir,
        &target,
        &resolve_tool(&toolchain.cc),
        &resolve_tool(&toolchain.cxx),
        &env,
    );
    prepare_build_dir(&build_dir, &source_dir, &fingerprint);

    let src = |name: &str| {
        let p = vendor.join(name);
        assert!(p.exists(), "vendored dependency missing: {}", p.display());
        p
    };

    let (program, before) = toolchain
        .cmake
        .split_first()
        .expect("a toolchain names the command that runs CMake");
    let mut cfg = Command::new(program);
    cfg.args(before)
        .arg("-S")
        .arg(&source_dir)
        .arg("-B")
        .arg(&build_dir)
        .arg("-DCMAKE_BUILD_TYPE=Release")
        .args(&toolchain.cmake_defines)
        // Static: the shim is linked into one shared object below, and
        // nothing else may resolve these symbols.
        .arg("-DBUILD_SHARED_LIBS=OFF")
        .arg("-DENABLE_TESTING=OFF")
        .arg("-DFETCHCONTENT_FULLY_DISCONNECTED=ON");
    // Each dependency Arjun's CMake would otherwise fetch, pointed at the
    // vendored tree instead. The name on the left is CMake's, the one on
    // the right is the directory's.
    for (project, dir) in [
        ("CADICAL", "cadical"),
        ("CRYPTOMINISAT5", "cryptominisat"),
        ("CADIBACK", "cadiback"),
        ("SBVA", "sbva"),
    ] {
        cfg.arg(format!(
            "-DFETCHCONTENT_SOURCE_DIR_{project}={}",
            src(dir).display()
        ));
    }
    // `Release` already implies `-O3`; naming the level here is what makes
    // `CXX_OPT_LEVEL` the one place it is decided, so moving it moves both
    // halves of the build together.
    cfg.arg(format!(
        "-DCMAKE_CXX_FLAGS=-DEIGEN_MPL2_ONLY -O{CXX_OPT_LEVEL} {}",
        toolchain.cxx_flags.join(" ")
    ))
    // The vendored tree has no .git, so Arjun's own git probe would bake
    // an EMPTY "Arjun SHA1:" into the binary — the identity every
    // consumer checks to spot a stale or foreign install. Pass the pin
    // explicitly; `arjun/CMakeLists.txt` was modified to honour it.
    .arg(format!("-DGIT_SHA1={}", arjun_pin(&vendor)));
    run(cfg, "cmake configure (Arjun stack)");
    write_fingerprint(&build_dir, &fingerprint);

    // The libraries merged below, not the projects' command-line programs,
    // which vitri does not use. `oracle` is not a dependency of `arjun`.
    let mut build = Command::new("cmake");
    build
        .arg("--build")
        .arg(&build_dir)
        .args(["--target", "arjun", "oracle"]);
    if let Ok(jobs) = std::env::var("NUM_JOBS") {
        build.arg("-j").arg(jobs);
    }
    run(build, "cmake build (Arjun stack)");

    // Layout produced by the projects above, in dependency order —
    // `--start-group` in `link_shim` makes the arjun <-> cms <-> cadical
    // cycle resolvable regardless. Asserted rather than globbed: a
    // silently-missing archive would link, then fail at the first Arjun
    // call with an undefined symbol.
    let deps = build_dir.join("_deps");
    let archives = vec![
        build_dir.join("lib/libarjun.a"),
        deps.join("sbva-build/lib/libsbva.a"),
        deps.join("cryptominisat5-build/lib/libcryptominisat5.a"),
        deps.join("cryptominisat5-build/lib/liboracle.a"),
        deps.join("cadiback-build/libcadiback.a"),
        deps.join("cadical-build/libcadical.a"),
    ];
    for a in &archives {
        assert!(
            a.exists(),
            "Arjun build produced no {} — build layout changed?",
            a.display()
        );
    }

    Libs {
        includes: vec![
            vendor.join("arjun/src"),
            // `cadical.hpp` for cadical_shim.cpp. Same tree the archive
            // above was built from, so the shim cannot drift from the
            // CaDiCaL it calls into.
            vendor.join("cadical/src"),
            // CryptoMiniSat's public headers are generated into the build
            // tree (as links into its source), so this path only exists
            // after the build above.
            deps.join("cryptominisat5-build/include"),
        ]
        .into_iter()
        .chain(toolchain.includes.iter().cloned())
        .collect(),
        archives,
    }
}
