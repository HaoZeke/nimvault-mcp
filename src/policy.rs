//! Mutate / read-only gates and CLI argv helpers (pure policy, no process I/O).

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::constants::{default_recipient_env, mutate_enabled, read_only_locked};
use crate::doctor::install_help_block;

pub fn blocked_mutate_message() -> String {
    if read_only_locked() {
        return "BLOCKED: NIMVAULT_MCP_READ_ONLY=1 — all mutating tools disabled (hard lock). \
list/status/who/check/scan/doctor/resolve_repo only. Call nimvault_doctor."
            .into();
    }
    "BLOCKED: set NIMVAULT_MCP_ALLOW_MUTATE=1 in MCP env to enable add/remove/mv/seal/rotate/unseal \
(writes `.vault/`; never returns secret file bodies). list/status/who/check/scan remain available. \
Call nimvault_doctor. See docs/SURVEY.md and docs/ARCHITECTURE.md."
        .into()
}

/// Write tools take a filesystem path, not file contents.
pub fn require_path_arg(path: &str) -> Result<String, String> {
    let p = path.trim();
    if p.is_empty() {
        return Err("an explicit path is required".into());
    }
    if p.contains(['\n', '\r', '\0']) {
        return Err("path must be a single filesystem path".into());
    }
    if p.contains("-----BEGIN ") {
        return Err("path must name a file".into());
    }
    Ok(p.to_string())
}

fn normalize_lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                _ => return None,
            },
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn is_within(root: &Path, path: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Resolve `user_path` against `root` and refuse `..`, absolute paths, and
/// symlinks that land outside the vault root. The returned path is absolute.
pub fn path_under_root(root: &Path, user_path: &str) -> Result<PathBuf, String> {
    let user_path = require_path_arg(user_path)?;
    let root = root
        .canonicalize()
        .map_err(|e| format!("repo root: {e}"))?;
    let raw = Path::new(&user_path);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    let logical = normalize_lexical(&joined).ok_or_else(|| {
        format!("path must stay under repo root ({})", root.display())
    })?;
    if !is_within(&root, &logical) {
        return Err(format!(
            "path must stay under repo root ({})",
            root.display()
        ));
    }
    let mut missing: Vec<OsString> = Vec::new();
    let mut base = logical.clone();
    while !base.as_os_str().is_empty() && !base.exists() {
        match base.file_name() {
            Some(name) => missing.push(name.to_os_string()),
            None => break,
        }
        if !base.pop() {
            break;
        }
    }
    missing.reverse();
    if base.as_os_str().is_empty() || !base.exists() {
        return Err(format!(
            "path must stay under repo root ({})",
            root.display()
        ));
    }
    let resolved = base
        .canonicalize()
        .map_err(|e| format!("path: {e}"))?;
    if !is_within(&root, &resolved) {
        return Err(format!(
            "path must stay under repo root ({})",
            root.display()
        ));
    }
    let mut out = resolved;
    for part in missing {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!(
                "path must stay under repo root ({})",
                root.display()
            ));
        }
        out.push(part);
    }
    if !is_within(&root, &out) {
        return Err(format!(
            "path must stay under repo root ({})",
            root.display()
        ));
    }
    Ok(out)
}

/// Build nimvault argv. Flags stay before `--`. User paths stay after `--`
/// so a file named `-p` or `--public-only` cannot become a cligen flag.
pub fn command_argv(
    op: &str,
    flags: &[&str],
    recipient: &Option<String>,
    positionals: &[String],
) -> Result<Vec<String>, String> {
    if op.is_empty() || op.starts_with('-') || op.contains([' ', '\n', '\r', '\0']) {
        return Err("internal command rejected".into());
    }
    let mut args = vec![op.to_string()];
    for flag in flags {
        if !flag.starts_with("--")
            || flag.contains([' ', '\n', '\r', '\0', '='])
            || *flag == "--"
        {
            return Err("internal flag rejected".into());
        }
        args.push((*flag).to_string());
    }
    push_recipient(&mut args, recipient)?;
    if !positionals.is_empty() {
        args.push("--".into());
        for path in positionals {
            let path = require_path_arg(path)?;
            args.push(path);
        }
    }
    Ok(args)
}

pub fn ensure_mutate() -> Result<(), String> {
    if mutate_enabled() {
        Ok(())
    } else {
        Err(blocked_mutate_message())
    }
}

pub fn enrich_error(e: impl AsRef<str>) -> String {
    let mut msg = format!("ERROR: {}", e.as_ref());
    let s = e.as_ref();
    if s.contains("not found") || s.contains("NIMVAULT_BIN") || s.contains("No repo_path") {
        msg.push_str(&install_help_block());
    }
    agent_view(&msg)
}

fn resolved_recipient(recipient: &Option<String>) -> Option<String> {
    recipient
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(default_recipient_env)
}

/// Reject values cligen or gpg would treat as a flag or as a second line.
pub fn validate_recipient(recipient: &str) -> Result<(), String> {
    if recipient.is_empty()
        || recipient.starts_with('-')
        || recipient.contains(['\n', '\r', '\0', '\t'])
    {
        return Err("recipient must be a key id, fingerprint, or email".into());
    }
    Ok(())
}

pub fn push_recipient(args: &mut Vec<String>, recipient: &Option<String>) -> Result<(), String> {
    let Some(r) = resolved_recipient(recipient) else {
        return Ok(());
    };
    validate_recipient(&r)?;
    // One argv element. A separate value that starts with '-' is a flag.
    args.push(format!("--recipient={r}"));
    Ok(())
}

pub fn trunc(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.len() <= max {
        t.to_string()
    } else {
        format!("{}\n… truncated ({} bytes total)", &t[..max], t.len())
    }
}

/// What the agent, the model, and the web may see.
///
/// Allowed: paths, opaque ids, rule names, line numbers, byte sizes,
/// sync state, recipient ids. Forbidden: file bodies, PEM, token
/// literals, DEKs. Every MCP tool result goes through this, including
/// FAILED paths.
pub fn agent_view(s: &str) -> String {
    let mut out = String::new();
    let mut in_pem = false;
    let mut pem_bytes = 0usize;
    for line in s.lines() {
        let t = line.trim();
        if t.starts_with("-----BEGIN ") && t.ends_with("-----") {
            in_pem = true;
            pem_bytes = 0;
            continue;
        }
        if in_pem {
            if t.starts_with("-----END ") {
                in_pem = false;
                out.push_str(&format!("[redacted pem {pem_bytes} bytes]\n"));
            } else {
                pem_bytes += t.len();
            }
            continue;
        }
        if looks_like_secret(t) {
            out.push_str(&format!("[redacted {} bytes]\n", t.len()));
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if in_pem {
        out.push_str(&format!("[redacted pem {pem_bytes} bytes]\n"));
    }
    out
}

fn has_sensitive_assignment(t: &str) -> bool {
    const KEYS: &[&str] = &[
        "passphrase",
        "password",
        "passwd",
        "secret",
        "token",
        "api_key",
        "api-key",
        "apikey",
        "private_key",
        "private-key",
        "pin",
    ];
    let lower = t.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        for key in KEYS {
            let kb = key.as_bytes();
            if bytes.len() - i < kb.len() || &bytes[i..i + kb.len()] != kb {
                continue;
            }
            let before_ok = i == 0 || {
                let b = bytes[i - 1];
                !b.is_ascii_alphanumeric() && b != b'_'
            };
            if !before_ok {
                continue;
            }
            let rest = lower[i + kb.len()..].trim_start();
            let Some(val) = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix('='))
            else {
                continue;
            };
            let val = val.trim().trim_matches(|c| c == '"' || c == '\'');
            if !val.is_empty() {
                return true;
            }
        }
        i += 1;
    }
    false
}

const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "sk_ant",
    "ghp_",
    "gho_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "ASIA",
    "cio_",
    "npm_",
];

fn has_secret_prefix(t: &str) -> bool {
    SECRET_PREFIXES.iter().any(|p| t.contains(p))
}

/// Redact a credential-shaped value. Recipient ids and emails stay, because
/// a long address is not a secret prefix and `who` is allowed to show it.
pub fn redact_embedded_secret(s: &str) -> String {
    if has_sensitive_assignment(s) || has_secret_prefix(s) {
        let t = agent_view(s).trim().to_string();
        if t.is_empty() {
            "[redacted]".into()
        } else {
            t
        }
    } else {
        s.to_string()
    }
}

fn looks_like_secret(t: &str) -> bool {
    if t.is_empty() {
        return false;
    }
    if has_sensitive_assignment(t) {
        return true;
    }
    // Integrity hashes and 16-char vault ids are shape, not contents.
    if is_hex(t, 16) || is_hex(t, 40) || is_hex(t, 64) {
        return false;
    }
    if has_secret_prefix(t) {
        return true;
    }
    if let Some((_, v)) = t.split_once('=') {
        let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
        if v.len() >= 20 && looks_token(v) {
            return true;
        }
    }
    looks_token(t)
}

fn is_hex(t: &str, n: usize) -> bool {
    t.len() == n && t.chars().all(|c| c.is_ascii_hexdigit())
}

fn looks_token(t: &str) -> bool {
    if t.len() < 32 {
        return false;
    }
    if is_hex(t, t.len()) && (t.len() == 16 || t.len() == 40 || t.len() == 64) {
        return false;
    }
    let keep = t
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '+' | '=' | '-' | '_'))
        .count();
    keep * 10 >= t.len() * 9
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trunc_short() {
        assert_eq!(trunc("hi", 10), "hi");
    }

    #[test]
    fn trunc_long() {
        let s = trunc(&"x".repeat(100), 10);
        assert!(s.contains("truncated"));
    }

    #[test]
    fn agent_view_redacts_pem() {
        let s = "keep\n-----BEGIN OPENSSH PRIVATE KEY-----\nabcDEF123==\n-----END OPENSSH PRIVATE KEY-----\npath=/tmp/id\n";
        let v = agent_view(s);
        assert!(v.contains("keep"));
        assert!(v.contains("[redacted pem"));
        assert!(!v.contains("abcDEF123"));
        assert!(v.contains("path=/tmp/id"));
    }

    #[test]
    fn agent_view_redacts_token_line() {
        let s = "export OPENAI_API_KEY=sk-abcdefghijklmnopqrstuvwxyz012345\n";
        let v = agent_view(s);
        assert!(v.contains("[redacted"));
        assert!(!v.contains("sk-abcdefghijklmnopqrstuvwxyz012345"));
    }

    #[test]
    fn path_arg_rejects_empty_multiline_and_key_body() {
        assert!(require_path_arg("  ").is_err());
        assert!(require_path_arg("a\nb").is_err());
        assert!(require_path_arg("-----BEGIN OPENSSH PRIVATE KEY-----\nabc").is_err());
        assert_eq!(
            require_path_arg("  secrets/a.txt  ").unwrap(),
            "secrets/a.txt"
        );
    }

    #[test]
    fn agent_view_keeps_ids_and_sizes() {
        let s = "  deadbeefdeadbeef  secrets/a.txt\n  [in-sync] secrets/a.txt\n  [ssh-private-key] secrets/id:3 bytes=411\n";
        let v = agent_view(s);
        assert!(v.contains("deadbeefdeadbeef"));
        assert!(v.contains("bytes=411"));
        assert!(v.contains("[in-sync]"));
    }

    #[test]
    fn agent_view_redacts_passphrase_assignment() {
        let s = "\
keep
passphrase=hunter2
password: correct horse battery staple
nimvault timed out (a passphrase prompt cannot be answered here)
";
        let v = agent_view(s);
        assert!(v.contains("keep"));
        assert!(!v.contains("hunter2"), "{v}");
        assert!(!v.contains("correct horse"), "{v}");
        assert!(v.contains("passphrase prompt"), "{v}");
    }

    #[test]
    fn command_argv_ends_options_before_dash_paths() {
        let args = command_argv(
            "add",
            &["--no-gitignore"],
            &Some("ABCD".into()),
            &["--public-only".into()],
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "add",
                "--no-gitignore",
                "--recipient=ABCD",
                "--",
                "--public-only"
            ]
        );
        let err = command_argv("unseal", &[], &Some("--allow-unsigned".into()), &[]).unwrap_err();
        assert!(err.contains("recipient"), "{err}");
        let sealed = command_argv("seal", &["--force"], &None, &[]).unwrap();
        assert_eq!(sealed, vec!["seal", "--force"]);
    }

    #[test]
    fn path_under_root_rejects_escape_and_keeps_dash_names() {
        let root = std::env::temp_dir().join(format!(
            "nv_mcp_root_{}_{}",
            std::process::id(),
            "confine"
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join("secrets/a.txt"), "x").unwrap();
        let outside = std::env::temp_dir().join(format!(
            "nv_mcp_out_{}_{}",
            std::process::id(),
            "confine"
        ));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("passwd"), "nope").unwrap();

        let ok = path_under_root(&root, "secrets/a.txt").unwrap();
        assert!(ok.ends_with("secrets/a.txt"), "{ok:?}");
        assert!(path_under_root(&root, "secrets/../../etc/passwd").is_err());
        assert!(path_under_root(&root, &outside.join("passwd").to_string_lossy()).is_err());
        let dashed = path_under_root(&root, "--public-only").unwrap();
        assert!(dashed.ends_with("--public-only"), "{dashed:?}");
        assert!(dashed.is_absolute());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
            assert!(path_under_root(&root, "link/passwd").is_err());
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
