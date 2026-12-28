//! Build processes a dead Bazel server left behind: parentless, working for an output
//! base and with no live server there.
#![forbid(unsafe_code)]
use crate::platform::{self, Process};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

/// The output base of a path below one of its execroots, and where that execroot is.
fn execroot(path: &Path) -> Option<(PathBuf, usize)> {
    let parts: Vec<Component> = path.components().collect();
    let is = |index: usize, name: &str| parts[index].as_os_str() == name;
    let execroot = (0..parts.len())
        .rev()
        .find(|index| is(*index, "execroot"))?;
    let sandboxed = execroot >= 3 && is(execroot - 3, "sandbox");
    let end = if sandboxed { execroot - 3 } else { execroot };
    Some((parts[..end].iter().collect(), execroot))
}

/// The output base `executable` was built in, when it is a Bazel build product.
fn output_base(executable: &Path) -> Option<PathBuf> {
    let (base, execroot) = execroot(executable)?;
    executable
        .components()
        .skip(execroot)
        .any(|part| part.as_os_str() == "bazel-out")
        .then_some(base)
}

/// Whether `executable` sits directly in a Bazel install base, `install/<md5>`, where
/// the tools a server runs its actions with are.
fn install_tool(executable: &Path) -> bool {
    let Some(base) = executable.parent() else {
        return false;
    };
    base.parent()
        .is_some_and(|install| install.ends_with("install"))
        && base
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// What a process was running for.
struct Origin {
    base: PathBuf,
    /// An install base tool runs an action: everything below it is that action.
    whole_tree: bool,
}

/// A build product says its output base itself, resolved against the working folder
/// when Bazel started it by a relative path. A tool of the install base only says it
/// through that folder.
fn origin(process: &Process) -> Option<Origin> {
    if install_tool(&process.executable) {
        return execroot(process.cwd.as_deref()?).map(|(base, _)| Origin {
            base,
            whole_tree: true,
        });
    }
    let built = if process.executable.is_absolute() {
        output_base(&process.executable)
    } else if process.executable.starts_with("bazel-out") {
        output_base(&process.cwd.as_ref()?.join(&process.executable))
    } else {
        None
    };
    built.map(|base| Origin {
        base,
        whole_tree: false,
    })
}

/// Anything but a plainly absent or dead server counts as alive.
fn has_server(base: &Path) -> bool {
    match fs::read_to_string(base.join("server/server.pid.txt")) {
        Ok(text) => text
            .trim()
            .parse::<u32>()
            .map_or(true, |pid| platform::identity(pid).is_some()),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn orphaned(process: &Process) -> Option<Origin> {
    if process.parent != Some(1) {
        return None;
    }
    origin(process).filter(|origin| !has_server(&origin.base))
}

fn end(process: &Process, whole_tree: bool) -> bool {
    let identity = &process.identity;
    if !whole_tree {
        return platform::signal_verified(identity, libc::SIGKILL).unwrap_or(false);
    }
    platform::signal_verified(identity, libc::SIGSTOP).unwrap_or(false)
        && platform::kill_tree(identity).is_ok()
}

/// Ends every orphaned build process of an output base below `within` and says how
/// many it ended, not counting what hung from them.
pub fn reap(within: &Path) -> u64 {
    let mut ended = 0;
    for candidate in platform::processes() {
        let Some(origin) = orphaned(&candidate).filter(|origin| origin.base.starts_with(within))
        else {
            continue;
        };
        let unchanged = platform::process(candidate.identity.pid)
            .is_some_and(|now| now == candidate && orphaned(&now).is_some());
        if unchanged && end(&candidate, origin.whole_tree) {
            ended += 1;
        }
    }
    ended
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Identity;

    fn process(parent: u32, executable: &Path) -> Process {
        Process {
            identity: Identity {
                pid: std::process::id(),
                birth: "fixture".into(),
            },
            parent: Some(parent),
            executable: executable.into(),
            cwd: None,
        }
    }

    fn orphan(process: &Process) -> bool {
        orphaned(process).is_some()
    }

    fn working_in(cwd: &Path, executable: &Path) -> Process {
        Process {
            cwd: Some(cwd.into()),
            ..process(1, executable)
        }
    }

    #[test]
    fn only_a_parentless_build_product_of_a_base_without_a_server_is_orphaned() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let built = base.join("execroot/_main/bazel-out/opt/bin/app/accept");
        let sandboxed = base.join("sandbox/darwin-sandbox/1/execroot/_main/bazel-out/opt/bin/t");
        assert!(orphan(&process(1, &built)));
        assert!(orphan(&process(1, &sandboxed)));
        assert!(!orphan(&process(42, &built)), "a live build's process");
        let nested = base.join("execroot/_main/_tmp/inner/execroot/_main/bazel-out/bin/t");
        assert_eq!(
            output_base(&nested),
            Some(base.join("execroot/_main/_tmp/inner")),
            "the base that built it, not one around it"
        );
        assert_eq!(output_base(&sandboxed), Some(base.clone()));
        for foreign in [
            "/usr/bin/sleep",
            "/work/execroot/tool",
            "/work/bazel-out/tool",
        ] {
            assert!(!orphan(&process(1, Path::new(foreign))), "{foreign}");
        }

        fs::create_dir_all(base.join("server")).unwrap();
        let server = base.join("server/server.pid.txt");
        for alive in [std::process::id().to_string(), "unreadable".into()] {
            fs::write(&server, &alive).unwrap();
            assert!(!orphan(&process(1, &built)), "server {alive}");
            assert!(!orphan(&process(1, &sandboxed)), "server {alive}");
        }
        fs::write(&server, i32::MAX.to_string()).unwrap();
        assert!(orphan(&process(1, &built)), "a server that is gone");
    }

    #[test]
    fn an_action_is_recognised_by_the_folder_it_works_in() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let execroot = base.join("execroot/_main");
        let sandbox = base.join("sandbox/darwin-sandbox/1/execroot/_main");
        let tool = Path::new("/elsewhere/install/0123456789abcdef0123456789abcdef/process-wrapper");
        let built = Path::new("bazel-out/opt-exec/bin/util/process_wrapper");
        for folder in [&execroot, &sandbox] {
            for (executable, whole_tree) in [(tool, true), (built, false)] {
                let found = orphaned(&working_in(folder, executable)).unwrap();
                assert_eq!(found.base, base, "{}", executable.display());
                assert_eq!(found.whole_tree, whole_tree);
            }
        }

        for (folder, executable) in [
            (root.path(), tool),
            (root.path(), built),
            (&execroot, Path::new("./server")),
            (&execroot, Path::new("/usr/bin/sleep")),
            (&execroot, Path::new("/opt/install/tools/server")),
            (
                &execroot,
                Path::new("/opt/0123456789abcdef0123456789abcdef/server"),
            ),
        ] {
            assert!(
                !orphan(&working_in(folder, executable)),
                "{}",
                executable.display()
            );
        }
        assert!(!orphan(&process(1, tool)), "a folder it cannot read");
        let mut child = working_in(&execroot, tool);
        child.parent = Some(42);
        assert!(!orphan(&child), "a live server's action");

        fs::create_dir_all(base.join("server")).unwrap();
        fs::write(
            base.join("server/server.pid.txt"),
            std::process::id().to_string(),
        )
        .unwrap();
        assert!(!orphan(&working_in(&execroot, tool)));
        assert!(!orphan(&working_in(&execroot, built)));
    }
}
