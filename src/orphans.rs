//! Build processes a dead Bazel server left behind: parentless, started from an output
//! base and with no live server there.
#![forbid(unsafe_code)]
use crate::platform::{self, Process};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

/// The output base `executable` was built in, when it is a Bazel build product.
fn output_base(executable: &Path) -> Option<PathBuf> {
    let parts: Vec<Component> = executable.components().collect();
    let is = |index: usize, name: &str| parts[index].as_os_str() == name;
    let execroot = (0..parts.len())
        .rev()
        .find(|index| is(*index, "execroot"))?;
    (execroot..parts.len()).find(|index| is(*index, "bazel-out"))?;
    let sandboxed = execroot >= 3 && is(execroot - 3, "sandbox");
    let end = if sandboxed { execroot - 3 } else { execroot };
    Some(parts[..end].iter().collect())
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

fn orphaned(process: &Process) -> bool {
    process.parent == Some(1)
        && output_base(&process.executable).is_some_and(|base| !has_server(&base))
}

/// Ends every orphaned build process below `within` and says how many it ended.
pub fn reap(within: &Path) -> u64 {
    let mut ended = 0;
    for candidate in platform::processes()
        .into_iter()
        .filter(|process| process.executable.starts_with(within) && orphaned(process))
    {
        let unchanged = platform::process(candidate.identity.pid)
            .is_some_and(|now| now == candidate && orphaned(&now));
        if unchanged
            && platform::signal_verified(&candidate.identity, libc::SIGKILL).unwrap_or(false)
        {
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
        }
    }

    #[test]
    fn only_a_parentless_build_product_of_a_base_without_a_server_is_orphaned() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let built = base.join("execroot/_main/bazel-out/opt/bin/app/accept");
        let sandboxed = base.join("sandbox/darwin-sandbox/1/execroot/_main/bazel-out/opt/bin/t");
        assert!(orphaned(&process(1, &built)));
        assert!(orphaned(&process(1, &sandboxed)));
        assert!(!orphaned(&process(42, &built)), "a live build's process");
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
            assert!(!orphaned(&process(1, Path::new(foreign))), "{foreign}");
        }

        fs::create_dir_all(base.join("server")).unwrap();
        let server = base.join("server/server.pid.txt");
        for alive in [std::process::id().to_string(), "unreadable".into()] {
            fs::write(&server, &alive).unwrap();
            assert!(!orphaned(&process(1, &built)), "server {alive}");
            assert!(!orphaned(&process(1, &sandboxed)), "server {alive}");
        }
        fs::write(&server, i32::MAX.to_string()).unwrap();
        assert!(orphaned(&process(1, &built)), "a server that is gone");
    }
}
