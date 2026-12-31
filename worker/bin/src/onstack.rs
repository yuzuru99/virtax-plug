//! The signal handlers of this process, Rust's, run on the alternate signal
//! stack. The worker links Go (worker/images, a c-archive): a signal that
//! lands on a thread while it runs Go code would otherwise run its handler,
//! and the kernel's frame, on that goroutine's small stack, past its end
//! into the next one, and Go's collector then finds a goroutine it cannot
//! unwind and ends the process. Go asks every handler a program that calls
//! Go installs to have SA_ONSTACK; signal-hook's, under tokio's signals,
//! has not.
//!
//! Nothing else of the worker may install a handler: clippy's
//! `disallowed-methods` (worker/bin/clippy.toml) refuses tokio's `signal`,
//! `sigaction` and `signal` of libc and nix outside this file, and a test
//! reads the sources for them too.
#![allow(clippy::disallowed_methods)]

use tokio::signal::unix::{Signal, SignalKind};

/// Registers the child signal now, so that tokio's reaping of children
/// dropped before they ended never installs its handler later, then gives
/// every handler of the process that lacks it SA_ONSTACK: those registered
/// so far, which is all of them once the program's own signals are. Go's
/// own handlers have it already. Within a tokio runtime.
pub fn handlers_on_their_own_stacks() -> std::io::Result<()> {
    drop(tokio::signal::unix::signal(SignalKind::child())?);
    for number in 1..=libc::SIGRTMAX() {
        on_its_own_stack(number);
    }
    Ok(())
}

/// The one way this worker listens for a signal: registered with tokio,
/// then every handler given SA_ONSTACK ([`handlers_on_their_own_stacks`]),
/// so that a signal listened for later comes with it too.
pub fn signal(kind: SignalKind) -> std::io::Result<Signal> {
    let listened = tokio::signal::unix::signal(kind)?;
    handlers_on_their_own_stacks()?;
    Ok(listened)
}

/// Gives the handler of signal `number`, if it has one of its own, SA_ONSTACK.
fn on_its_own_stack(number: libc::c_int) {
    // SAFETY: an all-zero sigaction is a valid value for sigaction to fill.
    let mut found: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: sigaction reads nothing and fills `found`, which lives through the call.
    if unsafe { libc::sigaction(number, std::ptr::null(), &raw mut found) } != 0 {
        return;
    }
    if found.sa_sigaction == libc::SIG_DFL
        || found.sa_sigaction == libc::SIG_IGN
        || found.sa_flags & libc::SA_ONSTACK != 0
    {
        return;
    }
    found.sa_flags |= libc::SA_ONSTACK;
    // SAFETY: the handler, its mask and its flags are as they were, SA_ONSTACK added.
    unsafe { libc::sigaction(number, &raw const found, std::ptr::null_mut()) };
}

/// The test binary's handlers, set before its first test as the worker's
/// are at its start: its tests spawn children by the hundred while others
/// run Go.
#[cfg(test)]
#[used]
#[unsafe(link_section = ".init_array")]
static IN_TESTS: extern "C" fn() = {
    extern "C" fn in_tests() {
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            let _ = runtime.block_on(async { handlers_on_their_own_stacks() });
        }
    }
    in_tests
};

#[cfg(test)]
mod tests {
    /// Signal `number`'s handler as installed: none for the default or
    /// ignored, else whether it has SA_ONSTACK.
    fn installed(number: libc::c_int) -> Option<bool> {
        // SAFETY: an all-zero sigaction is a valid value for sigaction to fill.
        let mut found: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: sigaction reads nothing and fills `found`, which lives through the call.
        let read = unsafe { libc::sigaction(number, std::ptr::null(), &raw mut found) };
        (read == 0 && found.sa_sigaction != libc::SIG_DFL && found.sa_sigaction != libc::SIG_IGN)
            .then_some(found.sa_flags & libc::SA_ONSTACK != 0)
    }

    /// A child dropped before it ends, as tests and the worker drop some,
    /// has tokio reap it on the child signal: that signal's handler runs on
    /// the alternate stack, as Go asks of a program that calls it.
    ///
    /// In a test binary this can hold without this file: in a c-archive,
    /// Go's initsig adds SA_ONSTACK (setsigstack) to the handlers already
    /// there when Go starts, and the constructor here registers SIGCHLD
    /// before it may. The worker registers its handlers after Go has
    /// started, and relies on this file for them.
    #[tokio::test]
    async fn the_child_signal_s_handler_runs_on_its_own_stack_once_tokio_reaps_an_orphan() {
        let child = tokio::process::Command::new("sleep")
            .arg("0.1")
            .spawn()
            .expect("a child");
        drop(child);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            installed(libc::SIGCHLD),
            Some(true),
            "SIGCHLD's handler has SA_ONSTACK"
        );
    }

    /// The stop signals a worker listens for run their handlers on the
    /// alternate stack.
    #[tokio::test]
    async fn the_stop_signals_handlers_run_on_their_own_stacks() {
        crate::ending::within(std::time::Duration::from_secs(60)).expect("listening");
        assert_eq!(installed(libc::SIGTERM), Some(true));
        assert_eq!(installed(libc::SIGINT), Some(true));
    }

    /// The places of the crates the worker links that install a handler,
    /// why each may, and the very lines it may have: every other is refused.
    /// onstack.rs, the one way in, is let have any.
    const MAY_INSTALL: [(&str, &str, Option<&[&str]>); 4] = [
        (
            "worker/bin/src/onstack.rs",
            "the one way in, which gives SA_ONSTACK",
            None,
        ),
        (
            "worker/bin/src/ending.rs",
            "SIGTERM and SIGINT, through onstack::signal",
            Some(&[
                "signal(SignalKind::terminate())",
                "signal(SignalKind::interrupt())",
            ]),
        ),
        (
            "guest/program/src/lib.rs",
            "stop_on_signals' SIGTERM and SIGINT, given SA_ONSTACK right after in all three starts",
            Some(&[
                "use tokio::signal::unix::{SignalKind, signal};",
                "signal(SignalKind::terminate())",
                "signal(SignalKind::interrupt())",
            ]),
        ),
        (
            "worker/vmm/src/vm/vcpu.rs",
            "the vmm's kick, installed only in the vmm's own process",
            Some(&["libc::sigaction(kick_signal()"]),
        ),
    ];

    /// Whether `line` installs a signal's handler, or names a way to:
    /// tokio's unix `signal` by any path or import, `ctrl_c` (SIGINT on
    /// unix), a call of a `signal(SignalKind::…)` in scope, signal-hook, or
    /// sigaction or libc's signal setting anything but SIG_IGN or SIG_DFL.
    /// tokio's windows signals set no handler.
    fn installs(line: &str) -> bool {
        let tokio_s = line.contains("unix::signal")
            || (line.contains("tokio::signal::unix")
                && line
                    .replace("tokio::signal::unix", "")
                    .replace("SignalKind", "")
                    .contains("signal"));
        let ctrl_c = line.contains("ctrl_c") && !line.contains("signal::windows");
        let ignored = line.contains("SIG_IGN") || line.contains("SIG_DFL");
        let set = (line.contains("sigaction(") || line.contains("libc::signal(")) && !ignored;
        tokio_s
            || ctrl_c
            || set
            || line.contains("signal(SignalKind::")
            || line.contains("signal_hook")
    }

    /// The source directories of every crate of this workspace the worker
    /// links (its normal dependencies, as far as they go, and itself), from
    /// cargo's own metadata.
    fn linked_sources() -> Vec<std::path::PathBuf> {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| String::from("cargo"));
        let metadata = std::process::Command::new(cargo)
            .args(["metadata", "--format-version", "1", "--offline"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("cargo metadata runs");
        assert!(
            metadata.status.success(),
            "{}",
            String::from_utf8_lossy(&metadata.stderr)
        );
        let metadata: serde_json::Value =
            serde_json::from_slice(&metadata.stdout).expect("cargo metadata reads");
        let packages = metadata["packages"].as_array().expect("packages");
        let nodes = metadata["resolve"]["nodes"].as_array().expect("nodes");
        let worker = packages
            .iter()
            .find(|package| package["name"] == "virtax-worker")
            .and_then(|package| package["id"].as_str())
            .expect("the worker");
        let mut linked = std::collections::BTreeSet::new();
        let mut next = vec![worker.to_owned()];
        while let Some(id) = next.pop() {
            if !linked.insert(id.clone()) {
                continue;
            }
            let node = nodes
                .iter()
                .find(|node| node["id"] == id.as_str())
                .expect("a node");
            for dependency in node["deps"].as_array().into_iter().flatten() {
                let normal = dependency["dep_kinds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|kind| kind["kind"].is_null());
                if normal && let Some(id) = dependency["pkg"].as_str() {
                    next.push(id.to_owned());
                }
            }
        }
        packages
            .iter()
            .filter(|package| package["source"].is_null())
            .filter(|package| package["id"].as_str().is_some_and(|id| linked.contains(id)))
            .filter_map(|package| package["manifest_path"].as_str())
            .filter_map(|manifest| {
                std::path::Path::new(manifest)
                    .parent()
                    .map(|at| at.join("src"))
            })
            .collect()
    }

    /// Nothing the worker links listens for a signal but through
    /// [`super::signal`], or at one of [`MAY_INSTALL`]: no other file of the
    /// workspace's crates it links names tokio's unix `signal`, signal-hook
    /// or a handler set through sigaction or signal (setting SIG_IGN or
    /// SIG_DFL installs none), so that none comes without SA_ONSTACK.
    #[test]
    fn nothing_but_onstack_registers_a_signal_handler() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("the workspace")
            .to_path_buf();
        let sources = linked_sources();
        assert!(
            sources
                .iter()
                .any(|source| source.ends_with("guest/program/src")),
            "the walk reaches what the worker links: {sources:?}"
        );
        let mut found = Vec::new();
        let mut directories = sources;
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(&directory)
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    directories.push(path);
                    continue;
                }
                if path.extension().is_none_or(|extension| extension != "rs") {
                    continue;
                }
                let at = path
                    .strip_prefix(&workspace)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                let allowed = MAY_INSTALL.iter().find(|(place, ..)| at == *place);
                if matches!(allowed, Some((_, _, None))) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("a source");
                let installing: Vec<&str> = text.lines().filter(|line| installs(line)).collect();
                match allowed {
                    Some((_, _, Some(lines))) => {
                        let each_once = lines.iter().all(|allowed| {
                            installing
                                .iter()
                                .filter(|line| line.contains(allowed))
                                .count()
                                == 1
                        });
                        if !each_once || installing.len() != lines.len() {
                            found.push(format!(
                                "{at} installs other than its {} lines: {installing:#?}",
                                lines.len()
                            ));
                        }
                    }
                    _ => found.extend(
                        installing
                            .iter()
                            .map(|line| format!("{at}: {}", line.trim())),
                    ),
                }
            }
        }
        assert!(
            found.is_empty(),
            "installs a signal handler outside onstack: {found:#?}"
        );
    }

    /// Every handler installed in this process, ours, Go's and Rust's own,
    /// runs on the alternate stack, once the worker's signals are listened
    /// for and tokio has reaped a child dropped before it ended.
    #[tokio::test]
    async fn every_handler_installed_runs_on_its_own_stack() {
        crate::ending::within(std::time::Duration::from_secs(60)).expect("listening");
        let _stop = virtax_program::stop_on_signals().expect("listening");
        super::handlers_on_their_own_stacks().expect("given");
        drop(
            tokio::process::Command::new("true")
                .spawn()
                .expect("a child"),
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let without: Vec<libc::c_int> = (1..=libc::SIGRTMAX())
            .filter(|number| installed(*number) == Some(false))
            .collect();
        assert!(
            without.is_empty(),
            "handlers without SA_ONSTACK: {without:?}"
        );
    }
}
