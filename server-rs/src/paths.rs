//! Path handling. `clean_path` is a pure function on the wire format (slash separated); `safe_path`
//! turns that into a real filesystem path and refuses anything that can escape `DATA_DIR`, including
//! a symlink in any component. The rules are the ones the Go server enforced, because a client that
//! currently sends `a/../b` or an absolute path must keep getting the same 400.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum PathError {
    InvalidPath,
    Traversal,
    Reserved,
    OutsideRoot,
    Symlink,
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            PathError::InvalidPath => "invalid path",
            PathError::Traversal => "path traversal",
            PathError::Reserved => "reserved path",
            PathError::OutsideRoot => "path outside data root",
            PathError::Symlink => "symlinks are not allowed",
        };
        f.write_str(s)
    }
}

/// Lexical normalisation of a slash-separated relative path: drop empty and `.` segments, resolve
/// `..` by removing the previous segment (or keeping a leading `..` so it can be rejected).
fn clean_relative(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().map(|s| *s != "..").unwrap_or(false) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out.join("/")
}

/// The API's path form: no leading slash, no backslash, no absolute path, no traversal, and nothing
/// whose final segment starts with `.nodrive`.
pub fn clean_path(p: &str) -> Result<String, PathError> {
    let trimmed = p.trim();
    let p = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if p.is_empty() {
        return Ok(String::new());
    }
    if p.contains('\\') || Path::new(p).is_absolute() {
        return Err(PathError::InvalidPath);
    }
    let c = clean_relative(p);
    if c == ".." || c.starts_with("../") {
        return Err(PathError::Traversal);
    }
    let base = c.rsplit('/').next().unwrap_or("");
    if base.starts_with('.') && base.to_lowercase().starts_with(".nodrive") {
        return Err(PathError::Reserved);
    }
    Ok(c)
}

/// True when `abs` is `base` itself or sits below it. Both must already be absolute and normalised.
pub fn is_within(abs: &Path, base: &Path) -> bool {
    abs == base || abs.starts_with(base)
}

fn lexical_join(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        out.push(part);
    }
    out
}

/// Resolve a cleaned path under `root`.
///
/// `exist` is the Go flag: when true the path must already resolve (symlinks fully followed) and the
/// result is the real path; when false the path may not exist yet, and an existing symlink anywhere
/// on the way is refused so a later write cannot land outside the data root.
pub fn safe_path(root: &Path, root_real: &Path, rel: &str, exist: bool) -> Result<PathBuf, PathError> {
    let full = lexical_join(root, rel);
    if !is_within(&full, root) {
        return Err(PathError::OutsideRoot);
    }
    if exist {
        let real = std::fs::canonicalize(&full).map_err(|_| PathError::OutsideRoot)?;
        if !is_within(&real, root_real) {
            return Err(PathError::OutsideRoot);
        }
        return Ok(real);
    }
    let mut current = root.to_path_buf();
    let rel_part = full.strip_prefix(root).unwrap_or(Path::new(""));
    for comp in rel_part.components() {
        if let Component::Normal(name) = comp {
            current.push(name);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => return Err(PathError::Symlink),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => break,
            }
        }
    }
    Ok(full)
}

/// The folder a path sits in, `""` at the root.
pub fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// Slash-separated path of `path` relative to `root`, the form state stores.
///
/// `safe_path` hands back a canonicalised path (`\\?\C:\…` on Windows) while the app holds the root
/// as given, so a plain `strip_prefix` silently fails and callers skip every entry. Both forms are
/// tried, and the canonical root covers a data dir reached through a symlink or a short name.
pub fn rel_of(root: &Path, root_real: &Path, path: &Path) -> Option<String> {
    for base in [root, root_real] {
        if let Ok(rel) = path.strip_prefix(base) {
            return Some(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    // Canonicalise the path itself: Windows short names and mixed case defeat a lexical compare.
    let real = std::fs::canonicalize(path).ok()?;
    let rel = real.strip_prefix(root_real).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}
/// The last segment of a path.
pub fn path_name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// True when `path` is `root` itself or nested below it.
pub fn subtree_of(path: &str, root: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

pub fn contains(list: &[String], value: &str) -> bool {
    list.iter().any(|v| v == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_path_matches_the_go_rules() {
        assert_eq!(clean_path("").unwrap(), "");
        assert_eq!(clean_path("/a/b.txt").unwrap(), "a/b.txt");
        assert_eq!(clean_path(" a//b/./c.txt ").unwrap(), "a/b/c.txt");
        assert_eq!(clean_path("a/../b.txt").unwrap(), "b.txt");
        assert_eq!(clean_path("a\\b").unwrap_err(), PathError::InvalidPath);
        assert_eq!(clean_path("../etc/passwd").unwrap_err(), PathError::Traversal);
        assert_eq!(clean_path("a/../../x").unwrap_err(), PathError::Traversal);
        // Only the final segment is reserved; a directory merely named like a part file is allowed,
        // which is what the Go rule did.
        assert_eq!(clean_path(".nodrive-part/x").unwrap(), ".nodrive-part/x");
        assert_eq!(clean_path("a/.nodrive-part").unwrap_err(), PathError::Reserved);
        assert_eq!(clean_path(".NODRIVE").unwrap_err(), PathError::Reserved);
        // A name that merely starts with a dot is fine.
        assert_eq!(clean_path(".gitignore").unwrap(), ".gitignore");
    }

    #[test]
    fn parent_and_name() {
        assert_eq!(parent_dir("a/b/c.txt"), "a/b");
        assert_eq!(parent_dir("c.txt"), "");
        assert_eq!(path_name("a/b/c.txt"), "c.txt");
        assert_eq!(path_name("c.txt"), "c.txt");
    }

    #[test]
    fn subtree_rules() {
        assert!(subtree_of("a", "a"));
        assert!(subtree_of("a/b", "a"));
        assert!(!subtree_of("ab", "a"));
    }
}
