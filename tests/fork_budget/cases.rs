use std::time::{Duration, Instant};

use super::Payload;
use super::fork_budget::{ForkOutcome, fork_with_kill_deadline, run_forked_with_deadline};

pub(super) fn run() {
    for (name, case) in [
        (
            "the_guarded_entry_returns_the_childs_payload",
            returned_payload as fn(),
        ),
        ("none_is_completed_none", completed_none),
        ("a_large_payload_crosses_the_pipe", large_payload),
        ("a_panicking_child_is_failed", panicking_child),
        (
            "an_expired_deadline_kills_and_reaps_the_child",
            killed_and_reaped,
        ),
        (
            "an_ignored_sigchld_runs_the_closure_inline",
            ignored_sigchld_runs_inline,
        ),
        (
            "a_child_reaped_by_someone_else_still_delivers_its_payload",
            reaped_elsewhere_still_delivers,
        ),
        #[cfg(target_os = "linux")]
        (
            "a_child_reparented_to_a_non_init_parent_exits_immediately",
            reparented_to_subreaper_exits_immediately,
        ),
        (
            "sa_nocldwait_runs_the_closure_inline",
            nocldwait_runs_inline,
        ),
        (
            "no_deadline_still_forks_and_delivers_its_payload",
            no_deadline_delivers,
        ),
        (
            "a_child_killed_by_a_signal_before_the_deadline_is_failed",
            signaled_child_is_failed,
        ),
        (
            "a_child_that_exits_nonzero_is_failed",
            nonzero_exit_child_is_failed,
        ),
        (
            "corrupt_and_truncated_pipe_bytes_are_failed",
            corrupt_and_truncated_pipe_bytes_fail,
        ),
    ] {
        #[cfg(target_os = "linux")]
        assert_eq!(
            super::fork_budget::threads_in_this_process(),
            Some(1),
            "fork tests require one process thread"
        );
        case();
        println!("test {name} ... ok");
    }
}

fn check_payload(size: usize) {
    let parent = std::process::id();
    let out = run_forked_with_deadline(Some(Instant::now() + Duration::from_secs(30)), || {
        Some(Payload::new(size))
    });
    let ForkOutcome::Completed(Some(payload)) = out else {
        panic!("expected a completed payload, got {out:?}");
    };
    assert_ne!(payload.pid, parent, "the guarded entry ran inline");
    assert_eq!(payload.bytes, Payload::new(size).bytes);
}

fn returned_payload() {
    check_payload(8);
}

fn large_payload() {
    check_payload(1 << 20);
}

fn completed_none() {
    let out = run_forked_with_deadline(Some(Instant::now() + Duration::from_secs(30)), || {
        None::<Payload>
    });
    assert_eq!(out, ForkOutcome::Completed(None));
}

fn panicking_child() {
    let out = run_forked_with_deadline(
        Some(Instant::now() + Duration::from_secs(30)),
        || -> Option<Payload> { panic!("intentional panic inside the forked child") },
    );
    let ForkOutcome::Failed(why) = out else {
        panic!("expected a failed child, got {out:?}");
    };
    assert!(why.contains("panicked"), "unexpected reason: {why}");
}

/// Runs `body` with `SIGCHLD` ignored, so the kernel reaps every child as it
/// exits, and restores the default disposition afterwards.
fn with_sigchld_ignored(body: impl FnOnce()) {
    // SAFETY: `signal` with a constant disposition; this process has one thread.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    body();
    // SAFETY: as above.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
}

fn ignored_sigchld_runs_inline() {
    with_sigchld_ignored(|| {
        assert!(
            !super::fork_budget::forking_is_sound(),
            "a process whose children are reaped on exit must not fork"
        );
        let out = run_forked_with_deadline(Some(Instant::now() + Duration::from_secs(30)), || {
            Some(Payload::new(8))
        });
        let ForkOutcome::Completed(Some(payload)) = out else {
            panic!("expected a completed payload, got {out:?}");
        };
        assert_eq!(payload.pid, std::process::id(), "the closure was forked");
    });
    assert!(super::fork_budget::forking_is_sound());
}

fn reaped_elsewhere_still_delivers() {
    // The guarded entry would run inline here, so call the transport directly:
    // this is the path a host reaping every child in its own handler takes.
    with_sigchld_ignored(|| {
        let out = fork_with_kill_deadline(Some(Instant::now() + Duration::from_secs(30)), || {
            Some(Payload::new(1 << 16))
        });
        let ForkOutcome::Completed(Some(payload)) = out else {
            panic!("expected a completed payload, got {out:?}");
        };
        assert_ne!(payload.pid, std::process::id(), "the closure ran inline");
        assert_eq!(payload.bytes, Payload::new(1 << 16).bytes);
    });
}

fn killed_and_reaped() {
    let out = fork_with_kill_deadline(Some(Instant::now()), || -> Option<Payload> {
        loop {
            // SAFETY: pause takes no arguments; the parent terminates this child.
            unsafe { libc::pause() };
        }
    });
    let ForkOutcome::Killed { pid } = out else {
        panic!("expected a killed child, got {out:?}");
    };
    let mut status = 0;
    // SAFETY: status is writable and WNOHANG cannot block. The PID is the child
    // just reaped by the transport, so this must report ECHILD.
    let ret = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    assert_eq!(ret, -1, "child {pid} was not reaped");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(target_os = "linux")]
fn reparented_to_subreaper_exits_immediately() {
    // Pass an expected parent PID that cannot match this test process's PID:
    // the forked child's real ppid is this process (!= 1), matching a child
    // reparented to a non-init subreaper. `tie_lifetime_to_parent` must exit 0
    // before reaching the sentinel `_exit(42)`.
    let dead_parent: libc::pid_t = 0;
    // SAFETY: single-threaded test binary (asserted in `run`); child immediately
    // invokes `tie_lifetime_to_parent` and `_exit`.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        super::fork_budget::tie_lifetime_to_parent(dead_parent);
        // SAFETY: unreachable when reparenting is detected; distinct exit code
        // catches the old `getppid() == 1` check.
        unsafe { libc::_exit(42) };
    }
    let mut status = 0;
    // SAFETY: `status` is writable and `pid` is our direct child.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(
        libc::WIFEXITED(status),
        "child did not exit normally: {status}"
    );
    assert_eq!(
        libc::WEXITSTATUS(status),
        0,
        "child kept running after reparenting to a non-init parent"
    );
}

/// Runs `body` with `SIGCHLD` configured with `SA_NOCLDWAIT` (default
/// disposition, not `SIG_IGN`) and restores the previous disposition after.
fn with_sigchld_nocldwait(body: impl FnOnce()) {
    // SAFETY: `sigaction` is a plain C struct; all zeroes gives an empty mask.
    let mut prev: libc::sigaction = unsafe { std::mem::zeroed() };
    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    act.sa_sigaction = libc::SIG_DFL;
    act.sa_flags = libc::SA_NOCLDWAIT;
    // SAFETY: single-threaded process; both pointers name live `sigaction`s.
    assert_eq!(
        unsafe { libc::sigaction(libc::SIGCHLD, &act, &mut prev) },
        0,
        "sigaction(SA_NOCLDWAIT) failed",
    );
    body();
    // SAFETY: restores the prior disposition saved above.
    assert_eq!(
        unsafe { libc::sigaction(libc::SIGCHLD, &prev, std::ptr::null_mut()) },
        0,
        "restoring SIGCHLD disposition failed",
    );
}

fn nocldwait_runs_inline() {
    with_sigchld_nocldwait(|| {
        assert!(
            !super::fork_budget::children_are_waitable(),
            "SA_NOCLDWAIT must mark children as not waitable",
        );
        assert!(
            !super::fork_budget::forking_is_sound(),
            "a process with SA_NOCLDWAIT must not fork",
        );
        let out = run_forked_with_deadline(Some(Instant::now() + Duration::from_secs(30)), || {
            Some(Payload::new(8))
        });
        let ForkOutcome::Completed(Some(payload)) = out else {
            panic!("expected a completed payload, got {out:?}");
        };
        assert_eq!(payload.pid, std::process::id(), "the closure was forked");
    });
    assert!(super::fork_budget::children_are_waitable());
    assert!(super::fork_budget::forking_is_sound());
}

fn no_deadline_delivers() {
    let parent = std::process::id();
    let out = run_forked_with_deadline(None, || Some(Payload::new(32)));
    let ForkOutcome::Completed(Some(payload)) = out else {
        panic!("expected a completed payload, got {out:?}");
    };
    assert_ne!(payload.pid, parent, "the guarded entry ran inline");
    assert_eq!(payload.bytes, Payload::new(32).bytes);
}

fn signaled_child_is_failed() {
    let out = run_forked_with_deadline(
        Some(Instant::now() + Duration::from_secs(30)),
        || -> Option<Payload> {
            // SAFETY: sends SIGKILL to this child process; never returns.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            unreachable!()
        },
    );
    let ForkOutcome::Failed(why) = out else {
        panic!("expected a failed child, got {out:?}");
    };
    assert_eq!(why, format!("child died on signal {}", libc::SIGKILL));
}

fn nonzero_exit_child_is_failed() {
    let out = run_forked_with_deadline(
        Some(Instant::now() + Duration::from_secs(30)),
        || -> Option<Payload> {
            // SAFETY: `_exit` terminates the child process immediately.
            unsafe { libc::_exit(7) }
        },
    );
    let ForkOutcome::Failed(why) = out else {
        panic!("expected a failed child, got {out:?}");
    };
    assert_eq!(why, "child exited nonzero (exit 7)");
}

fn corrupt_and_truncated_pipe_bytes_fail() {
    use super::fork_payload::{Dec, ForkPayload};

    #[derive(Debug, PartialEq)]
    struct TruncatedPayload;

    impl ForkPayload for TruncatedPayload {
        fn encode(&self, out: &mut Vec<u8>) {
            // Write fewer bytes than `decode` expects after the Some(1) tag.
            out.extend_from_slice(&[0x12, 0x34]);
        }

        fn decode(d: &mut Dec<'_>) -> Option<Self> {
            let _ = d.get_u32()?;
            Some(Self)
        }
    }

    let truncated =
        run_forked_with_deadline(Some(Instant::now() + Duration::from_secs(30)), || {
            Some(TruncatedPayload)
        });
    let ForkOutcome::Failed(why) = truncated else {
        panic!("expected a decode failure, got {truncated:?}");
    };
    assert_eq!(why, "could not decode child result");

    // A child that exits 0 before writing the tag leaves an empty pipe.
    let missing = run_forked_with_deadline(
        Some(Instant::now() + Duration::from_secs(30)),
        || -> Option<Payload> {
            // SAFETY: `_exit` terminates the child before writing to the pipe.
            unsafe { libc::_exit(0) }
        },
    );
    let ForkOutcome::Failed(why) = missing else {
        panic!("expected missing-result failure, got {missing:?}");
    };
    assert_eq!(why, "child result missing or corrupt");
}
