//! What the vendored C++ build needs installed, checked before either half of
//! it starts.
//!
//! One table: the check reads it, every failure message prints install commands
//! built from it, and `docs/building.md` publishes those same commands.

use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use super::run::have;

/// How the build looks for one prerequisite.
enum Probe {
    /// The named program answers `--version`.
    OnPath(&'static str),
    /// The chosen C and C++ compilers answer `--version` and the C++ compiler
    /// compiles C++20 `constexpr std::vector`. Which programs those are comes
    /// from [`super::toolchain::find_cxx`], not from the table.
    Compiler,
    /// The chosen archiver (`AR`/`ar` on native, `emar` on Emscripten) accepts
    /// GNU `-M` (MRI) scripts.
    Archiver,
    /// A one-file program using all three libraries compiles and links.
    Links,
}

/// Which builds need a prerequisite: the native one, the one for Emscripten,
/// or both.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Needed {
    Both,
    Native,
    Emscripten,
}

impl Needed {
    /// Whether the build about to run has to have this one.
    fn covers(self, emscripten: bool) -> bool {
        match self {
            Needed::Both => true,
            Needed::Native => !emscripten,
            Needed::Emscripten => emscripten,
        }
    }
}

/// One prerequisite of the vendored C++ build: which builds need it, how the
/// build looks for it, and the package that carries it in each package manager
/// the failure message offers.
struct Prereq {
    /// What the build looks for, worded as the message names it.
    what: &'static str,
    needed: Needed,
    probe: Probe,
    apt: &'static str,
    dnf: &'static str,
    /// Where it comes from when no package manager carries it; empty when the
    /// install commands the message prints already cover it.
    otherwise: &'static str,
}

/// THE prerequisite list: [`require_prereqs`] checks these in order, every
/// failure message prints install commands built from them, and a unit test
/// verifies `docs/building.md` publishes those same commands.
const PREREQS: &[Prereq] = &[
    Prereq {
        what: "a C++20 compiler (gcc 12 or newer)",
        needed: Needed::Native,
        probe: Probe::Compiler,
        apt: "build-essential gcc-12 g++-12",
        dnf: "gcc-c++",
        otherwise: "",
    },
    Prereq {
        what: "an archiver that accepts GNU `ar -M` scripts",
        needed: Needed::Native,
        probe: Probe::Archiver,
        apt: "",
        dnf: "",
        otherwise: "",
    },
    Prereq {
        what: "the Emscripten C++ compiler",
        needed: Needed::Emscripten,
        probe: Probe::OnPath("em++"),
        apt: "",
        dnf: "",
        otherwise: SDK,
    },
    Prereq {
        what: "the Emscripten archiver",
        needed: Needed::Emscripten,
        probe: Probe::Archiver,
        apt: "",
        dnf: "",
        otherwise: SDK,
    },
    Prereq {
        what: "CMake",
        needed: Needed::Both,
        probe: Probe::OnPath("cmake"),
        apt: "cmake",
        dnf: "cmake",
        otherwise: "",
    },
    Prereq {
        what: "pkg-config",
        needed: Needed::Both,
        probe: Probe::OnPath("pkg-config"),
        apt: "pkg-config",
        dnf: "pkgconf-pkg-config",
        otherwise: "",
    },
    Prereq {
        what: "the GMP, MPFR and zlib development packages",
        needed: Needed::Native,
        probe: Probe::Links,
        apt: "libgmp-dev libmpfr-dev zlib1g-dev",
        dnf: "gmp-devel mpfr-devel zlib-devel",
        otherwise: "",
    },
];

/// What to do about a tool the Emscripten SDK carries and no package manager
/// does.
const SDK: &str = "Install the Emscripten SDK and source its emsdk_env.sh \
                   (docs/building.md).";

/// Check every prerequisite, before either half of the build starts.
///
/// Unconditional, because none of the ways [`super::toolchain::find_cxx`] can
/// arrive at a compiler implies that CMake, pkg-config, a GNU-compatible
/// archiver or the system libraries are installed. Cheap upfront probes buy the
/// difference between a sentence naming the missing tool and a CMake configure
/// error, or a wall of linker or archiver noise minutes into the build.
pub(crate) fn require_prereqs(out_dir: &Path, compilers: Option<(&str, &str)>, ar: &str) {
    let emscripten = compilers.is_none();
    for prereq in PREREQS.iter().filter(|p| p.needed.covers(emscripten)) {
        let wrong = match prereq.probe {
            // Both halves: CMake configures the vendored projects with a C
            // compiler as well, and [`super::toolchain::find_cxx`] derives its
            // name from the C++ one rather than being told it.
            Probe::Compiler => {
                let (cc, cxx) = compilers.expect("a native build names its compilers");
                if !have(cxx) || !have(cc) {
                    Some(format!(
                        "the build needs `{cxx}` and `{cc}`, and at least one does not \
                         run. Install them, or name the C++ one in VITRI_CXX"
                    ))
                } else if !supports_cpp20_constexpr_vector(out_dir, cxx) {
                    Some(format!(
                        "`{cxx}` cannot compile C++20 `constexpr std::vector` (Arjun \
                         needs GCC 12 or newer). Install a newer compiler, or name one \
                         in VITRI_CXX"
                    ))
                } else {
                    None
                }
            }
            Probe::Archiver => match probe_ar_mri(out_dir, ar) {
                Ok(()) => None,
                Err(ArProbeError::Spawn(e)) => Some(if emscripten {
                    if e.kind() == ErrorKind::NotFound {
                        format!("`{ar}` is not on PATH")
                    } else {
                        format!("`{ar}` failed to run: {e}")
                    }
                } else if e.kind() == ErrorKind::NotFound {
                    format!(
                        "`{ar}` is not on PATH. Install GNU binutils, or name an \
                         archiver in AR"
                    )
                } else {
                    format!("`{ar}` failed to run ({e}); set AR to override")
                }),
                Err(ArProbeError::NoMri) => Some(if emscripten {
                    format!("`{ar}` does not accept `-M` (MRI) scripts")
                } else {
                    format!(
                        "`{ar}` does not accept GNU `-M` (MRI) scripts (vitri needs \
                         GNU `ar`, not BSD/Apple `ar`). Install GNU binutils, or name \
                         a compatible archiver in AR"
                    )
                }),
            },
            Probe::OnPath(tool) => (!have(tool)).then(|| format!("`{tool}` is not on PATH")),
            Probe::Links => {
                let (_, cxx) = compilers.expect("a native build names its compilers");
                (!links_system_libs(out_dir, cxx))
                    .then(|| format!("at least one is missing or unusable with `{cxx}`"))
            }
        };
        if let Some(detail) = wrong {
            let how = if prereq.otherwise.is_empty() {
                format!(
                    "Install every prerequisite with one of:\n{}",
                    install_commands()
                )
            } else {
                prereq.otherwise.to_string()
            };
            panic!(
                "vitri's vendored C++ stack needs {}, and {detail}.\n{how}\n\
                 docs/building.md says what each one is for.",
                prereq.what,
            );
        }
    }
}

/// One install command per package manager, each covering EVERY
/// prerequisite: a machine missing one is usually missing more, and a
/// command that ends the problem beats four that each end a quarter of it.
pub(crate) fn install_commands() -> String {
    let packages = |pick: fn(&Prereq) -> &'static str| {
        PREREQS
            .iter()
            .map(pick)
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let commands = [
        (
            format!("sudo apt install {}", packages(|p| p.apt)),
            "Debian/Ubuntu",
        ),
        (
            format!("sudo dnf install {}", packages(|p| p.dnf)),
            "Fedora/RHEL",
        ),
    ];
    let width = commands.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    commands
        .iter()
        .map(|(c, platform)| format!("  {c:width$}   # {platform}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why [`probe_ar_mri`] rejected an archiver.
#[derive(Debug)]
pub(crate) enum ArProbeError {
    Spawn(std::io::Error),
    NoMri,
}

/// Verify that `ar` runs and accepts GNU `-M` (MRI) scripts, which `link_shim`
/// uses to fold the vendored archives into one `libvitri_arjun.a`.
pub(crate) fn probe_ar_mri(out_dir: &Path, ar: &str) -> Result<(), ArProbeError> {
    let probe = out_dir.join("probe_ar_mri.a");
    let _ = std::fs::remove_file(&probe);
    let script = format!("create {}\nsave\nend\n", probe.display());

    let mut child = Command::new(ar)
        .arg("-M")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(ArProbeError::Spawn)?;

    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(script.as_bytes()).is_ok());
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    let created = probe.is_file();
    let _ = std::fs::remove_file(&probe);

    if wrote && ok && created {
        Ok(())
    } else {
        Err(ArProbeError::NoMri)
    }
}

/// Arjun uses C++20 `constexpr std::vector` copies, which GCC 11 cannot
/// compile even with `-std=c++20`. Probe it upfront so an older compiler fails
/// immediately instead of minutes into CMake.
fn supports_cpp20_constexpr_vector(out_dir: &Path, cxx: &str) -> bool {
    let probe = out_dir.join("probe_cpp20_vector.cpp");
    let obj = out_dir.join("probe_cpp20_vector.o");
    std::fs::write(
        &probe,
        "#include <vector>\n\
         constexpr int check() {\n\
             std::vector<int> a{1, 2, 3};\n\
             std::vector<int> b = a;\n\
             b.push_back(4);\n\
             return static_cast<int>(b.size());\n\
         }\n\
         static_assert(check() == 4);\n",
    )
    .expect("write C++20 probe");

    let ok = Command::new(cxx)
        .args(["-std=c++20", "-c", "-o"])
        .arg(&obj)
        .arg(&probe)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = std::fs::remove_file(&obj);
    ok
}

/// GMP, MPFR and zlib are system packages — deliberately NOT vendored. Both
/// GMP and MPFR are LGPL, so folding them in statically would attach LGPL
/// relinking obligations to every binary built from this Apache-2.0 crate.
/// They are therefore always taken from the system, which is why their
/// absence has to be a build failure rather than a fallback.
fn links_system_libs(out_dir: &Path, cxx: &str) -> bool {
    let probe = out_dir.join("probe_system_libs.cpp");
    std::fs::write(
        &probe,
        "#include <gmpxx.h>\n#include <mpfr.h>\n#include <zlib.h>\n\
         int main(){ mpz_class z(1); mpfr_t f; mpfr_init(f); mpfr_clear(f); \
         (void)zlibVersion(); return z.get_si()-1; }\n",
    )
    .expect("write system-lib probe");

    Command::new(cxx)
        .args(["-std=c++20", "-o"])
        .arg(out_dir.join("probe_system_libs"))
        .arg(&probe)
        .args(["-lgmpxx", "-lgmp", "-lmpfr", "-lz"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
