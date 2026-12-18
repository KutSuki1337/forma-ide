//! Conservative hook-policy check and per-invocation protection for writes.
//! The policy check is not a lock on the repository or its configuration.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::{complete, input_error, local_path, parse, run, CommandSpec, GitRepo};

const MAX_POLICY_NAMES: usize = 16 * 1024;
const POLICY_KEYS: &str =
    r"^(core\.(hookspath|worktree)|hook\..*|include(if)?\..*|extensions\.worktreeconfig)$";

pub(super) const INDEX_HOOKS: &[&str] = &["post-index-change", "pre-auto-gc"];
pub(super) const COMMIT_HOOKS: &[&str] = &[
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "post-rewrite",
    "reference-transaction",
    "post-index-change",
    "pre-auto-gc",
];

impl GitRepo {
    pub(super) fn require_no_hooks(&self, hooks: &[&str]) -> io::Result<()> {
        // Check names from directly visible Git configuration only. Refuse
        // includes rather than following them, even if a condition seems false.
        // Never expose names or values from a hook declaration or probe error.
        self.require_direct_hook_config()?;
        if [
            "GIT_CONFIG",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        {
            return Err(unverified());
        }
        let mut probe = self
            .base_config(false)
            .args([
                "config",
                "--no-includes",
                "--null",
                "--name-only",
                "--get-regexp",
                POLICY_KEYS,
            ])
            .capture_limit(MAX_POLICY_NAMES);
        if let Some(directory) = std::env::var_os("XDG_CONFIG_HOME") {
            let directory = Path::new(&directory);
            if !directory.is_absolute() || local_path(directory).is_err() {
                return Err(unverified());
            }
            probe = probe.env("XDG_CONFIG_HOME", directory);
        }
        let checked = run(&probe).and_then(complete).map_err(|_| unverified())?;
        check_policy_names(checked.exit_code, &checked.stdout, &checked.stderr)?;

        let directory = self.git_dir.join("hooks");
        match fs::symlink_metadata(&directory) {
            Ok(meta) if !meta.file_type().is_dir() || reparse(&meta) => {
                return Err(unverified());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(unverified()),
            Ok(_) => {}
        }
        for name in hooks {
            let meta = match fs::symlink_metadata(directory.join(name)) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(unverified()),
            };
            #[cfg(unix)]
            let active = {
                use std::os::unix::fs::PermissionsExt;
                !meta.file_type().is_file() || meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let active = true;
            if active || reparse(&meta) {
                return Err(input_error(
                    "active Git commit/reference or index hook found; use regular Git to honor project checks",
                ));
            }
        }
        Ok(())
    }

    fn require_direct_hook_config(&self) -> io::Result<()> {
        for marker in ["commondir", "config.worktree"] {
            match fs::symlink_metadata(self.git_dir.join(marker)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(unverified()),
            }
        }
        match fs::symlink_metadata(self.git_dir.join("config")) {
            Ok(meta) if meta.file_type().is_file() && !reparse(&meta) => Ok(()),
            _ => Err(unverified()),
        }
    }
}

fn check_policy_names(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> io::Result<()> {
    match (code, stdout, stderr) {
        (Some(1), [], []) => Ok(()),
        (Some(0), _, []) => {
            let mut keys = parse::fields(stdout).map_err(|_| unverified())?;
            if keys.any(|key| key == b"core.hookspath" || key.starts_with(b"hook.")) {
                Err(configured())
            } else {
                // A matched include / worktree key, invalid framing, and an
                // unexpected successful but empty probe all refuse the write.
                Err(unverified())
            }
        }
        _ => Err(unverified()),
    }
}

fn configured() -> io::Error {
    input_error("a Git hook is configured; use regular Git to honor project checks")
}

fn unverified() -> io::Error {
    input_error("Git hook policy could not be verified; use regular Git to honor project checks")
}

#[cfg(windows)]
fn reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(_: &fs::Metadata) -> bool {
    false
}

pub(super) struct WriteHookProfile {
    _temporary: TempDir,
    directory: PathBuf,
}

impl WriteHookProfile {
    pub(super) fn new(repo: &GitRepo) -> io::Result<Self> {
        let parent = std::env::temp_dir().canonicalize()?;
        local_path(&parent)?;
        if parent.starts_with(&repo.root) {
            return Err(unverified());
        }
        let temporary = tempfile::Builder::new()
            .prefix("forma-write-hooks-")
            .tempdir_in(parent)?;
        #[cfg(windows)]
        let directory = super::git_windows_directory(&temporary.path().canonicalize()?)?;
        #[cfg(not(windows))]
        let directory = temporary.path().to_path_buf();
        Ok(Self {
            _temporary: temporary,
            directory,
        })
    }

    pub(super) fn command(&self, command: CommandSpec) -> CommandSpec {
        write_command(command, &self.directory)
    }
}

/// Keep classic hooks and config-defined hooks on the known write events
/// disabled in the child even if policy changes after a successful check.
/// This is defense in depth, never a substitute for refusing configured policy.
pub(super) fn write_command(command: CommandSpec, empty_hooks: &Path) -> CommandSpec {
    let mut path = OsString::from("core.hooksPath=");
    path.push(empty_hooks);
    let mut command =
        command
            .arg("-c")
            .arg(path)
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]);
    for event in COMMIT_HOOKS {
        command = command.arg("-c").arg(format!("hook.{event}.enabled=false"));
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_profile_disables_classic_and_configured_hook_events_without_spawning() {
        let empty = std::env::temp_dir().join("unused hook settings fixture");
        let command = write_command(CommandSpec::new("not-started"), &empty).arg("update-index");
        let mut path = OsString::from("core.hooksPath=");
        path.push(&empty);
        let has_config = |expected: &std::ffi::OsStr| {
            command
                .args
                .windows(2)
                .any(|args| args[0] == "-c" && args[1] == expected)
        };
        assert!(has_config(&path));
        for key in [
            "hook.post-index-change.enabled=false",
            "hook.reference-transaction.enabled=false",
            "hook.pre-auto-gc.enabled=false",
            "maintenance.auto=false",
        ] {
            assert!(has_config(std::ffi::OsStr::new(key)));
        }
        assert_eq!(command.args.last().unwrap(), "update-index");
    }

    #[test]
    fn only_a_definitive_empty_hook_policy_probe_passes() {
        assert!(check_policy_names(Some(1), b"", b"").is_ok());
        for (code, out, err) in [
            (
                Some(0),
                b"hook.MixedCase.enabled\0".as_slice(),
                b"".as_slice(),
            ),
            (Some(0), b"hook.jobs\0", b""),
            (Some(0), b"core.hookspath\0", b""),
            (Some(0), b"includeIf.onbranch:main.path\0", b""),
            (Some(0), b"extensions.worktreeconfig\0", b""),
            (Some(0), b"hook.MixedCase.enabled", b""),
            (Some(0), b"", b""),
            (Some(1), b"", b"unexpected"),
            (Some(2), b"", b""),
            (None, b"", b""),
        ] {
            let error = check_policy_names(code, out, err).unwrap_err().to_string();
            assert!(error.contains("hook"));
            assert!(!error.contains("MixedCase") && !error.contains("unexpected"));
        }
    }
}
