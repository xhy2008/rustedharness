use std::path::{Component, Path, PathBuf};

use crate::error::{HarnessError, Result};

/// Directories that are never useful to browse or index.
pub const SKIP_DIRS: &[&str] = &["target", "node_modules", "dist", "build"];

/// R1–R4 path rules.
///
/// * R1 relative paths are anchored at the session cwd
/// * R2 shell invocations never inherit a persistent cwd (handled by proc)
/// * R3 outputs are displayed relative to the workspace root
/// * R4 any resolved path escaping the workspace root is rejected, unless it
///   falls under an explicitly granted extra root (the temp directory, where
///   the harness spills long tool output)
#[derive(Debug, Clone)]
pub struct WorkspacePathResolver {
    cwd: PathBuf,
    root: PathBuf,
    extra_roots: Vec<PathBuf>,
}

impl WorkspacePathResolver {
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self> {
        let cwd = cwd.into();
        let cwd = dunce::canonicalize(&cwd).map_err(|e| {
            HarnessError::tool(
                "E_INVALID_CWD",
                format!("cannot use session cwd {}: {e}", cwd.display()),
            )
        })?;
        Ok(Self {
            root: cwd.clone(),
            cwd,
            extra_roots: Vec::new(),
        })
    }

    /// Allow paths under `dir` in addition to the workspace root. The temp
    /// directory is granted this way so the agent can read the logs that
    /// [`crate::spill`] writes, which by definition sit outside the workspace.
    pub fn with_extra_root(mut self, dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        // Compare canonical paths: on macOS `/tmp` is a symlink into
        // `/private/tmp`, and a lexical prefix test would then never match.
        let dir = dunce::canonicalize(&dir).unwrap_or(dir);
        self.extra_roots.push(dir);
        self
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a user/model supplied path while enforcing R4.
    pub fn resolve(&self, input: &str) -> Result<PathBuf> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(self.cwd.clone());
        }
        let raw = shell_path(input);
        let joined = if raw.is_absolute() {
            raw
        } else {
            self.cwd.join(raw)
        };
        let lexical = normalize_lexically(&joined);
        let resolved = if lexical.exists() {
            dunce::canonicalize(&lexical).map_err(|e| {
                HarnessError::tool(
                    "E_IO",
                    format!("cannot resolve {}: {e}", self.display_rel(&lexical)),
                )
            })?
        } else {
            // For new files resolve the nearest existing ancestor and re-attach
            // the remaining components, following symlinks on the way.
            let (base, rest) = split_existing_ancestor(&lexical);
            let base = dunce::canonicalize(&base).unwrap_or(base);
            let candidate = rest.iter().fold(base, |p, c| p.join(c));
            candidate
        };
        let allowed = resolved.starts_with(&self.root)
            || self
                .extra_roots
                .iter()
                .any(|extra| resolved.starts_with(extra));
        if !allowed {
            return Err(HarnessError::PathEscape {
                path: input.to_string(),
                root: self.display_rel(&self.root),
            });
        }
        Ok(resolved)
    }

    /// Resolve an existing path (file or directory).
    pub fn resolve_existing(&self, input: &str) -> Result<PathBuf> {
        let path = self.resolve(input)?;
        if !path.exists() {
            return Err(HarnessError::tool(
                "E_NOT_FOUND",
                format!("not found: {}", self.display_rel(&path)),
            ));
        }
        Ok(path)
    }

    /// Path for display: relative to the workspace root, forward slashes.
    pub fn display_rel(&self, path: &Path) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path);
        let mut s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() {
            s = ".".to_string();
        }
        s
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) => out.push(comp.as_os_str()),
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// Turn the POSIX paths printed by Git Bash (and MSYS/Cygwin tools) into the
/// Windows paths they actually name. Without this, `/tmp/x` lexes as
/// `<current-drive>:\\tmp\\x`, so a file the shell just wrote is reported as
/// outside every granted root. Other platforms keep their paths untouched.
fn shell_path(input: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let normalized = input.replace('\\', "/");
        if normalized == "/tmp" {
            return std::env::temp_dir();
        }
        if let Some(rest) = normalized.strip_prefix("/tmp/") {
            return std::env::temp_dir().join(rest);
        }
        if let Some(rest) = normalized.strip_prefix("/cygdrive/") {
            return drive_path(rest);
        }
        let bytes = normalized.as_bytes();
        if bytes.len() >= 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() {
            let after_drive = bytes.get(2);
            if after_drive.is_none() || after_drive == Some(&b'/') {
                return drive_path(&normalized[1..]);
            }
        }
        PathBuf::from(input)
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(input)
    }
}

#[cfg(windows)]
fn drive_path(input: &str) -> PathBuf {
    let mut chars = input.chars();
    let Some(drive) = chars.next() else {
        return PathBuf::from(input);
    };
    if !drive.is_ascii_alphabetic() {
        return PathBuf::from(input);
    }
    let rest: String = chars.collect();
    let rest = rest.trim_start_matches('/').replace('/', "\\");
    let mut path = format!("{}:\\", drive.to_ascii_uppercase());
    path.push_str(&rest);
    PathBuf::from(path)
}

fn split_existing_ancestor(path: &Path) -> (PathBuf, Vec<std::ffi::OsString>) {
    let mut base = path.to_path_buf();
    let mut rest = Vec::new();
    while !base.exists() {
        match base.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                let parent = base.parent().map(|p| p.to_path_buf());
                match parent {
                    Some(p) if p != base => base = p,
                    _ => break,
                }
            }
            None => break,
        }
    }
    rest.reverse();
    (base, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn workspace() -> (tempfile::TempDir, WorkspacePathResolver) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "hello").unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/b.txt"), "world").unwrap();
        let resolver = WorkspacePathResolver::new(dir.path()).unwrap();
        (dir, resolver)
    }

    #[test]
    fn r1_relative_paths_anchor_at_cwd() {
        let (dir, r) = workspace();
        assert_eq!(
            r.resolve("a.txt").unwrap(),
            dunce::canonicalize(dir.path()).unwrap().join("a.txt")
        );
        assert_eq!(r.display_rel(&r.resolve("sub/b.txt").unwrap()), "sub/b.txt");
    }

    #[test]
    fn r1_dot_resolves_to_cwd() {
        let (_d, r) = workspace();
        assert_eq!(r.resolve(".").unwrap(), r.cwd());
        assert_eq!(r.display_rel(&r.resolve("").unwrap()), ".");
    }

    #[test]
    fn r4_parent_escape_is_rejected() {
        let (_d, r) = workspace();
        let err = r.resolve("../outside.txt").unwrap_err();
        assert_eq!(err.code(), "E_PATH_ESCAPE");
        let err = r.resolve("sub/../../outside.txt").unwrap_err();
        assert_eq!(err.code(), "E_PATH_ESCAPE");
    }

    #[test]
    fn r4_granted_extra_root_is_allowed() {
        let (dir, r) = workspace();
        let extra = tempfile::tempdir().unwrap();
        let r = r.with_extra_root(extra.path());
        fs::write(extra.path().join("log.txt"), "spilled").unwrap();
        let path = extra.path().join("log.txt");
        assert_eq!(
            r.resolve(path.to_str().unwrap()).unwrap(),
            dunce::canonicalize(extra.path()).unwrap().join("log.txt")
        );
        assert!(r
            .resolve(dir.path().join("a.txt").to_str().unwrap())
            .is_ok());
    }

    #[test]
    fn r4_extra_root_does_not_open_its_neighbours() {
        let (_d, r) = workspace();
        let extra = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        fs::write(sibling.path().join("secret.txt"), "nope").unwrap();
        let r = r.with_extra_root(extra.path());
        let path = sibling.path().join("secret.txt");
        assert_eq!(
            r.resolve(path.to_str().unwrap()).unwrap_err().code(),
            "E_PATH_ESCAPE"
        );
    }

    #[test]
    fn r4_absolute_escape_is_rejected() {
        let (_d, r) = workspace();
        let err = r.resolve("/etc/passwd").unwrap_err();
        assert_eq!(err.code(), "E_PATH_ESCAPE");
    }

    #[test]
    fn absolute_path_inside_root_is_allowed() {
        let (dir, r) = workspace();
        let inside = dunce::canonicalize(dir.path()).unwrap().join("a.txt");
        assert_eq!(r.resolve(inside.to_str().unwrap()).unwrap(), inside);
    }

    #[test]
    fn new_nested_file_resolves_inside_root() {
        let (dir, r) = workspace();
        let p = r.resolve("new/deep/file.txt").unwrap();
        assert!(p.starts_with(dunce::canonicalize(dir.path()).unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn shell_paths_map_to_windows_paths() {
        let temp = std::env::temp_dir();
        assert_eq!(shell_path("/tmp"), temp);
        assert_eq!(shell_path("/tmp/log.txt"), temp.join("log.txt"));
        assert_eq!(
            shell_path("/c/Users/name/file").to_string_lossy(),
            r"C:\Users\name\file"
        );
        assert_eq!(shell_path("/cygdrive/d/work").to_string_lossy(), r"D:\work");
    }

    #[cfg(windows)]
    #[test]
    fn git_bash_tmp_is_inside_the_granted_temp_root() {
        let (_d, r) = workspace();
        let r = r.with_extra_root(std::env::temp_dir());
        let resolved = r.resolve("/tmp/rhm-probe.txt").unwrap();
        assert!(resolved.starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;
        let (dir, r) = workspace();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "x").unwrap();
        symlink(outside.path(), dir.path().join("link")).unwrap();
        let err = r.resolve("link/secret").unwrap_err();
        assert_eq!(err.code(), "E_PATH_ESCAPE");
    }

    #[test]
    fn display_rel_is_forward_slashed() {
        let (_d, r) = workspace();
        let p = r.resolve("sub/b.txt").unwrap();
        assert!(!r.display_rel(&p).contains('\\'));
    }
}
