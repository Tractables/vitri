//! Unit tests for the pure halves of the build script (`build/*.rs`) and its
//! documentation sync with `docs/building.md` and CaDiCaL's `CMakeLists.txt`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[allow(dead_code)]
const CXX_OPT_LEVEL: u32 = 3;

#[allow(dead_code)]
#[path = "../../../build/cmake.rs"]
mod cmake;
#[allow(dead_code)]
#[path = "../../../build/link.rs"]
mod link;
#[allow(dead_code)]
#[path = "../../../build/prereqs.rs"]
mod prereqs;
#[allow(dead_code)]
#[path = "../../../build/run.rs"]
mod run;
#[allow(dead_code)]
#[path = "../../../build/toolchain.rs"]
mod toolchain;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "vitri-build-test-{}-{}-{id}",
            std::process::id(),
            label
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn docs_building_publishes_the_exact_install_commands_prereqs_reports() {
    let published = include_str!("../../../docs/building.md");
    let commands = prereqs::install_commands();
    assert!(!commands.trim().is_empty());
    for command in commands.lines() {
        let command = command.trim();
        assert!(
            published.contains(command),
            "docs/building.md does not publish the install command build/prereqs.rs reports:\n  {command}",
        );
    }
}

#[test]
fn docs_building_lists_every_gcc_version_find_cxx_searches() {
    assert_eq!(toolchain::GCC_VERSIONS.first().copied(), Some("15"));
    let published = include_str!("../../../docs/building.md");
    for version in toolchain::GCC_VERSIONS {
        let token = format!("`g++-{version}`");
        assert!(
            published.contains(&token),
            "docs/building.md does not mention {token} from GCC_VERSIONS",
        );
    }
}

#[test]
fn derive_cc_from_cxx_rewrites_only_the_basename() {
    let cases = [
        ("g++", "gcc"),
        ("g++-15", "gcc-15"),
        ("g++-12", "gcc-12"),
        ("x86_64-linux-gnu-g++-14", "x86_64-linux-gnu-gcc-14"),
        ("/usr/bin/g++-14", "/usr/bin/gcc-14"),
        ("/opt/g++/bin/g++-14", "/opt/g++/bin/gcc-14"),
        ("clang++", "clang"),
        ("clang++-18", "clang-18"),
        (
            "/opt/clang++-18/bin/clang++-18",
            "/opt/clang++-18/bin/clang-18",
        ),
        ("/opt/g++/bin/clang++", "/opt/g++/bin/clang"),
        ("c++", "cc"),
        ("c++-14", "cc-14"),
        ("/usr/bin/c++", "/usr/bin/cc"),
        ("/opt/c++/bin/c++", "/opt/c++/bin/cc"),
        ("/opt/g++/bin/c++", "/opt/g++/bin/cc"),
        ("x86_64-linux-gnu-c++", "x86_64-linux-gnu-cc"),
        ("x86_64-linux-gnu-c++-14", "x86_64-linux-gnu-cc-14"),
        ("/opt/c++/bin/g++-12", "/opt/c++/bin/gcc-12"),
        ("nvc++", "nvc++"),
        ("icpx", "icpx"),
    ];
    for (cxx, expected_cc) in cases {
        assert_eq!(
            toolchain::derive_cc_from_cxx(cxx),
            expected_cc,
            "derive_cc_from_cxx({cxx:?})",
        );
    }
}

#[test]
fn native_toolchain_treats_unset_and_empty_emscripten_prefix_as_unset() {
    let unset = toolchain::Toolchain::native_with_prefix_check(
        "gcc-12".into(),
        "g++-12".into(),
        "ar".into(),
        None,
    );
    assert_eq!(unset.cc, "gcc-12");
    assert_eq!(unset.cxx, "g++-12");
    assert_eq!(unset.ar, "ar");

    let empty = toolchain::Toolchain::native_with_prefix_check(
        "gcc-12".into(),
        "g++-12".into(),
        "ar".into(),
        Some(OsString::new()),
    );
    assert_eq!(empty.cc, "gcc-12");
    assert_eq!(empty.cxx, "g++-12");
}

#[test]
#[should_panic(expected = "VITRI_EMSCRIPTEN_PREFIX")]
fn native_toolchain_refuses_non_empty_emscripten_prefix() {
    let _ = toolchain::Toolchain::native_with_prefix_check(
        "gcc-12".into(),
        "g++-12".into(),
        "ar".into(),
        Some(OsString::from("/opt/emscripten-prefix")),
    );
}

#[test]
fn cache_env_vars_cover_all_gmp_and_emscripten_search_variables() {
    for required in [
        "VITRI_EMSCRIPTEN_PREFIX",
        "PKG_CONFIG_PATH",
        "CPATH",
        "LIBRARY_PATH",
        "EM_CONFIG",
    ] {
        assert!(
            cmake::CACHE_ENV_VARS.contains(&required),
            "CACHE_ENV_VARS is missing {required}",
        );
    }
}

#[test]
fn cmake_fingerprint_changes_when_any_tracked_input_changes() {
    let base_env: Vec<(&str, Option<OsString>)> = vec![
        ("VITRI_EMSCRIPTEN_PREFIX", None),
        (
            "PKG_CONFIG_PATH",
            Some(OsString::from("/gmp-a/lib/pkgconfig")),
        ),
        ("CPATH", Some(OsString::from("/gmp-a/include"))),
        ("LIBRARY_PATH", Some(OsString::from("/gmp-a/lib"))),
        ("EM_CONFIG", None),
    ];
    let base = cmake::format_fingerprint(
        Path::new("/src/a/arjun"),
        "x86_64-unknown-linux-gnu",
        "/usr/bin/gcc-12",
        "/usr/bin/g++-12",
        &base_env,
    );

    assert_ne!(
        base,
        cmake::format_fingerprint(
            Path::new("/src/b/arjun"),
            "x86_64-unknown-linux-gnu",
            "/usr/bin/gcc-12",
            "/usr/bin/g++-12",
            &base_env,
        )
    );
    assert_ne!(
        base,
        cmake::format_fingerprint(
            Path::new("/src/a/arjun"),
            "wasm32-unknown-emscripten",
            "/usr/bin/gcc-12",
            "/usr/bin/g++-12",
            &base_env,
        )
    );
    assert_ne!(
        base,
        cmake::format_fingerprint(
            Path::new("/src/a/arjun"),
            "x86_64-unknown-linux-gnu",
            "/usr/bin/gcc-14",
            "/usr/bin/g++-12",
            &base_env,
        )
    );
    assert_ne!(
        base,
        cmake::format_fingerprint(
            Path::new("/src/a/arjun"),
            "x86_64-unknown-linux-gnu",
            "/usr/bin/gcc-12",
            "/usr/bin/g++-14",
            &base_env,
        )
    );

    for (idx, new_val) in [
        (0, Some(OsString::new())),
        (1, Some(OsString::from("/gmp-b/lib/pkgconfig"))),
        (2, None),
        (3, Some(OsString::from("/gmp-b/lib"))),
        (4, Some(OsString::from("/home/user/.emscripten"))),
    ] {
        let mut mutated = base_env.clone();
        mutated[idx].1 = new_val;
        assert_ne!(
            base,
            cmake::format_fingerprint(
                Path::new("/src/a/arjun"),
                "x86_64-unknown-linux-gnu",
                "/usr/bin/gcc-12",
                "/usr/bin/g++-12",
                &mutated,
            ),
            "changing env entry {} did not change fingerprint",
            base_env[idx].0,
        );
    }
}

#[test]
fn prepare_build_dir_preserves_matching_cache_and_wipes_on_mismatch() {
    let dir = TempDir::new("cmake-fp");
    let build_dir = dir.path().join("arjun-build");
    let source_dir = Path::new("/src/a/arjun");
    let fp1 = cmake::format_fingerprint(
        source_dir,
        "x86_64-unknown-linux-gnu",
        "/usr/bin/gcc-12",
        "/usr/bin/g++-12",
        &[(
            "PKG_CONFIG_PATH",
            Some(OsString::from("/gmp-a/lib/pkgconfig")),
        )],
    );

    // Cold directory: create and populate cache + fingerprint.
    cmake::prepare_build_dir(&build_dir, source_dir, &fp1);
    std::fs::write(
        build_dir.join("CMakeCache.txt"),
        format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\n", source_dir.display()),
    )
    .unwrap();
    let sentinel = build_dir.join("stale.o");
    std::fs::write(&sentinel, b"ok").unwrap();
    cmake::write_fingerprint(&build_dir, &fp1);

    // Identical fingerprint preserves the existing build directory.
    cmake::prepare_build_dir(&build_dir, source_dir, &fp1);
    assert!(sentinel.is_file());

    // Changing any fingerprinted input wipes the build directory.
    let fp2 = cmake::format_fingerprint(
        source_dir,
        "x86_64-unknown-linux-gnu",
        "/usr/bin/gcc-12",
        "/usr/bin/g++-12",
        &[(
            "PKG_CONFIG_PATH",
            Some(OsString::from("/gmp-b/lib/pkgconfig")),
        )],
    );
    cmake::prepare_build_dir(&build_dir, source_dir, &fp2);
    assert!(!sentinel.exists());
    assert!(build_dir.is_dir());

    // Mismatched CMAKE_HOME_DIRECTORY wipes even if the fingerprint file matched.
    std::fs::write(
        build_dir.join("CMakeCache.txt"),
        "CMAKE_HOME_DIRECTORY:INTERNAL=/some/other/source\n",
    )
    .unwrap();
    std::fs::write(&sentinel, b"ok").unwrap();
    cmake::write_fingerprint(&build_dir, &fp2);
    cmake::prepare_build_dir(&build_dir, source_dir, &fp2);
    assert!(!sentinel.exists());
}

#[test]
fn cadical_defines_match_vendored_cmake_lists() {
    let cmake = include_str!("../../../vendor/arjun/upstream/cadical/CMakeLists.txt");
    link::verify_cadical_defines(cmake).expect("vendored CaDiCaL CMakeLists.txt must match");
}

#[test]
fn cadical_defines_check_ignores_comments_and_rejects_extra_defines() {
    let commented_out = "\
        # NBUILD is only in a comment here\n\
        target_compile_definitions(cadical PRIVATE\n\
            NCONTRACTS\n\
            NTRACING\n\
            NCLOSEFROM\n\
            NUNLOCKED\n\
            $<$<NOT:$<CONFIG:Debug>>:NDEBUG>)\n";
    let err = link::verify_cadical_defines(commented_out)
        .expect_err("a commented-out define must not satisfy the check");
    assert!(err.contains("NBUILD"), "{err}");

    let extra_define = "\
        target_compile_definitions(cadical PRIVATE\n\
            NCONTRACTS\n\
            NTRACING\n\
            NBUILD\n\
            NCLOSEFROM\n\
            NUNLOCKED\n\
            NEXTRA\n\
            $<$<NOT:$<CONFIG:Debug>>:NDEBUG>)\n";
    let err = link::verify_cadical_defines(extra_define)
        .expect_err("an unexpected upstream define must fail the check");
    assert!(err.contains("NEXTRA"), "{err}");

    let missing_block = "add_library(cadical STATIC foo.cpp)\n";
    assert!(link::verify_cadical_defines(missing_block).is_err());
}
