//! Invoke the nimvault CLI (no shell) + repo discovery + audit.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::constants::{audit_log_path, default_repo_env, nimvault_bin_env};

const DEFAULT_TIMEOUT_SECS: u64 = 600;
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct NimvaultOutput {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl NimvaultOutput {
    pub fn display(&self) -> String {
        let mut parts = Vec::new();
        if !self.stdout.is_empty() {
            parts.push(self.stdout.trim_end().to_string());
        }
        if !self.stderr.is_empty() {
            parts.push(format!("stderr:\n{}", self.stderr.trim_end()));
        }
        if parts.is_empty() {
            format!(
                "(no output; exit {})",
                self.code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into())
            )
        } else {
            parts.join("\n")
        }
    }
}

fn resolve_bin() -> Result<PathBuf, String> {
    if let Some(p) = nimvault_bin_env() {
        let pb = PathBuf::from(&p);
        if pb.is_file() {
            return Ok(pb);
        }
        return Err(format!(
            "NIMVAULT_BIN not a file: {p}{}",
            crate::doctor::install_help_block()
        ));
    }
    which::which("nimvault").map_err(|e| {
        format!(
            "nimvault not found on PATH ({e}). Set NIMVAULT_BIN or install the CLI.{}",
            crate::doctor::install_help_block()
        )
    })
}

/// Prefer explicit path, then NIMVAULT_DEFAULT_REPO, then walk up for `.vault/`.
pub fn resolve_workdir(repo_path: &Option<String>) -> Result<PathBuf, String> {
    let chosen = repo_path
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(default_repo_env);

    if let Some(p) = chosen {
        let path = PathBuf::from(&p);
        if !path.exists() {
            return Err(format!(
                "repo_path does not exist: {p}. Pass the git root that contains .vault/ \
                 (or set NIMVAULT_DEFAULT_REPO)."
            ));
        }
        return Ok(path);
    }

    // Walk up from CWD looking for .vault/config or .vault/manifest.gpg
    let mut dir = std::env::current_dir().map_err(|e| format!("Cannot get current dir: {e}"))?;
    loop {
        let vault = dir.join(".vault");
        if vault.join("config").is_file() || vault.join("manifest.gpg").is_file() {
            return Ok(dir);
        }
        if !dir.pop() {
            break;
        }
    }

    Err("No repo_path and no .vault found walking up from CWD. \
         Pass repo_path=…/git/root or set NIMVAULT_DEFAULT_REPO, or cd into a vaulted repo."
        .into())
}

pub fn audit(tool: &str, workdir: &Path, extra: &str) {
    let Some(path) = audit_log_path() else {
        return;
    };
    let line = format!(
        "{}\t{}\t{}\t{}\n",
        chrono_lite_now(),
        tool,
        workdir.display(),
        extra.replace(['\t', '\n'], " ")
    );
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn chrono_lite_now() -> String {
    // Avoid chrono dep: ISO-ish from system time
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

fn canonical_dir(dir: &Path) -> Result<PathBuf, String> {
    dir.canonicalize()
        .map_err(|e| format!("repo path: {e}"))
}

fn audit_summary(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.starts_with("--recipient=") {
                "--recipient=<set>".to_string()
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn scrub_child_env(cmd: &mut Command) {
    // The MCP process may have been started under a preload or proxychains.
    // nimvault, gpg, and age must not inherit that.
    for key in ["LD_PRELOAD", "LD_AUDIT", "DYLD_INSERT_LIBRARIES"] {
        cmd.env_remove(key);
    }
    let proxied: Vec<String> = std::env::vars()
        .filter_map(|(k, _)| k.starts_with("PROXYCHAINS_").then_some(k))
        .collect();
    for key in proxied {
        cmd.env_remove(key);
    }
}

fn prepare_cmd(cmd: &mut Command) {
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    {
        // New group so a timeout can signal gpg/age children, not only nimvault.
        cmd.process_group(0);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("NIMVAULT_NONINTERACTIVE", "1");
    scrub_child_env(cmd);
}

#[cfg(unix)]
fn signal_group(pid: u32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let _ = unsafe { kill(-(pid as i32), 9) };
}

struct GroupKill {
    pid: Option<u32>,
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            #[cfg(unix)]
            signal_group(pid);
            #[cfg(not(unix))]
            let _ = pid;
        }
    }
}

async fn reap(child: &mut Child, killer: &mut GroupKill) {
    if let Some(pid) = killer.pid.take() {
        #[cfg(unix)]
        signal_group(pid);
        #[cfg(not(unix))]
        let _ = pid;
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

async fn read_capped<R>(mut reader: R, cap: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if buf.len() >= cap {
            return Ok((buf, true));
        }
        let n = reader.read(&mut tmp).await?;
        if n == 0 {
            return Ok((buf, false));
        }
        let room = cap - buf.len();
        if n > room {
            buf.extend_from_slice(&tmp[..room]);
            return Ok((buf, true));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn collect_child(mut child: Child, limit: Duration) -> Result<NimvaultOutput, String> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "stdout pipe missing".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "stderr pipe missing".to_string())?;
    let mut killer = GroupKill { pid: child.id() };
    let read_out = read_capped(stdout, MAX_CAPTURE_BYTES);
    let read_err = read_capped(stderr, MAX_CAPTURE_BYTES);
    tokio::pin!(read_out);
    tokio::pin!(read_err);
    let mut out_buf: Option<Vec<u8>> = None;
    let mut err_buf: Option<Vec<u8>> = None;
    let mut read_err_msg: Option<String> = None;
    let mut truncated = false;
    let joined = timeout(limit, async {
        loop {
            tokio::select! {
                biased;
                r = &mut read_out, if out_buf.is_none() && !truncated => {
                    match r {
                        Ok((_buf, true)) => truncated = true,
                        Ok((buf, false)) => out_buf = Some(buf),
                        Err(e) => read_err_msg = Some(format!("nimvault read failed: {e}")),
                    }
                }
                r = &mut read_err, if err_buf.is_none() && !truncated => {
                    match r {
                        Ok((_buf, true)) => truncated = true,
                        Ok((buf, false)) => err_buf = Some(buf),
                        Err(e) => read_err_msg = Some(format!("nimvault read failed: {e}")),
                    }
                }
            }
            if truncated || read_err_msg.is_some() || (out_buf.is_some() && err_buf.is_some()) {
                break;
            }
        }
    })
    .await;
    if joined.is_err() {
        reap(&mut child, &mut killer).await;
        return Err(format!(
            "nimvault timed out after {}s and was killed",
            limit.as_secs()
        ));
    }
    if truncated || read_err_msg.is_some() {
        reap(&mut child, &mut killer).await;
        // Drop captured bytes. A killed child must not echo them back.
        drop(out_buf);
        drop(err_buf);
        if truncated {
            return Err(format!(
                "nimvault output exceeded {MAX_CAPTURE_BYTES} bytes and was killed"
            ));
        }
        return Err(read_err_msg.unwrap_or_else(|| "nimvault read failed".into()));
    }
    let out = out_buf.unwrap_or_default();
    let err = err_buf.unwrap_or_default();
    let status = match timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            reap(&mut child, &mut killer).await;
            return Err(format!("nimvault wait failed: {e}"));
        }
        Err(_) => {
            reap(&mut child, &mut killer).await;
            return Err("nimvault timed out after closing pipes and was killed".into());
        }
    };
    killer.pid = None;
    Ok(NimvaultOutput {
        ok: status.success(),
        code: status.code(),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}

#[allow(dead_code)] // public helper for callers that skip sticky session
pub async fn run_nimvault(
    args: &[String],
    repo_path: &Option<String>,
) -> Result<NimvaultOutput, String> {
    let workdir = canonical_dir(&resolve_workdir(repo_path)?)?;
    let tool = args.first().map(|s| s.as_str()).unwrap_or("?");
    audit(tool, &workdir, &audit_summary(args));
    run_nimvault_in(args, &workdir).await
}

/// Like [`run_nimvault`] but remembers resolved root on `session` for sticky `repo_path`.
pub async fn run_nimvault_session(
    session: &crate::session::Session,
    args: &[String],
    repo_path: &Option<String>,
) -> Result<NimvaultOutput, String> {
    let effective = session.prefer_repo_arg(repo_path);
    let workdir = canonical_dir(&resolve_workdir(&effective)?)?;
    session.remember_root(workdir.clone());
    let tool = args.first().map(|s| s.as_str()).unwrap_or("?");
    audit(tool, &workdir, &audit_summary(args));
    // Prefer libnimvault for any op that has a symbol; CLI only if None / load miss.
    // The wait runs off the async worker so a hung gpg call cannot stall the runtime.
    let args_owned = args.to_vec();
    let workdir_owned = workdir.clone();
    let inproc = tokio::task::spawn_blocking(move || {
        crate::inproc::try_inproc(&args_owned, &workdir_owned)
    })
    .await
    .map_err(|e| format!("inproc task failed: {e}"))?;
    if let Some((ok, stdout, stderr)) = inproc {
        return Ok(NimvaultOutput {
            ok,
            code: Some(if ok { 0 } else { 1 }),
            stdout,
            stderr,
        });
    }
    run_nimvault_in(args, &workdir).await
}

/// Probe CLI without requiring a vault workdir (version / help).
pub async fn probe_cli(args: &[String]) -> Result<NimvaultOutput, String> {
    let bin = resolve_bin()?;
    let mut cmd = Command::new(&bin);
    cmd.args(args);
    prepare_cmd(&mut cmd);
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
    collect_child(child, Duration::from_secs(30)).await
}

/// Human-readable CLI identity for doctor / version tools.
pub async fn cli_identity() -> (bool, String) {
    let bin = match resolve_bin() {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let path = bin.display().to_string();
    match probe_cli(&["--version".into()]).await {
        Ok(o) => {
            let blob = format!("{}{}", o.stdout, o.stderr);
            let line = blob
                .lines()
                .find(|l| l.to_ascii_lowercase().contains("nimvault"))
                .or_else(|| blob.lines().next())
                .unwrap_or("")
                .trim();
            if line.is_empty() || line.eq_ignore_ascii_case("unknown version") {
                (true, format!("{path} (version string missing; binary OK)"))
            } else {
                (true, format!("{path} — {line}"))
            }
        }
        Err(e) => (false, format!("{path}: {e}")),
    }
}

pub async fn run_nimvault_in(args: &[String], dir: &Path) -> Result<NimvaultOutput, String> {
    run_nimvault_in_timeout(args, dir, Duration::from_secs(DEFAULT_TIMEOUT_SECS)).await
}

async fn run_nimvault_in_timeout(
    args: &[String],
    dir: &Path,
    limit: Duration,
) -> Result<NimvaultOutput, String> {
    let bin = resolve_bin()?;
    // nimvault resolves the vault from --vault, then NIMVAULT_VAULT_REPO,
    // then `git rev-parse`. A directory that holds `.vault/` but is not the
    // git toplevel would otherwise be ignored. Pin the directory already resolved.
    let dir = canonical_dir(dir)?;
    let mut cmd = Command::new(&bin);
    cmd.args(args);
    cmd.current_dir(&dir);
    prepare_cmd(&mut cmd);
    let op = args.first().map(String::as_str).unwrap_or("");
    if !matches!(
        op,
        "--help" | "-h" | "--version" | "-V" | "version" | "help"
    ) {
        cmd.env("NIMVAULT_VAULT_REPO", &dir);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
    collect_child(child, limit).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex;

    /// Serialise env mutation across async tests in this module.
    static ENV_LOCK: Mutex<()> = Mutex::const_new(());

    #[tokio::test]
    async fn help_runs_if_installed() {
        let _g = ENV_LOCK.lock().await;
        // Avoid inheriting NIMVAULT_BIN trap from a sibling test that raced before locking.
        let prev_bin = std::env::var_os("NIMVAULT_BIN");
        std::env::remove_var("NIMVAULT_BIN");
        if which::which("nimvault").is_err() {
            if let Some(v) = prev_bin {
                std::env::set_var("NIMVAULT_BIN", v);
            }
            return;
        }
        let o = run_nimvault_in(&["--help".into()], Path::new("."))
            .await
            .expect("run");
        if let Some(v) = prev_bin {
            std::env::set_var("NIMVAULT_BIN", v);
        } else {
            std::env::remove_var("NIMVAULT_BIN");
        }
        let blob = format!("{}{}", o.stdout, o.stderr);
        assert!(
            blob.to_ascii_lowercase().contains("nimvault")
                || blob.contains("SUBCMD")
                || blob.contains("seal"),
            "{blob}"
        );
    }

    /// MCP session path must use libnimvault for seal/add when loaded — prove by
    /// pointing NIMVAULT_BIN at a trap that fails if the CLI is ever spawned.
    #[tokio::test]
    async fn session_mutate_uses_inproc_not_cli_spawn() {
        let _g = ENV_LOCK.lock().await;
        struct RestoreEnv {
            bin: Option<std::ffi::OsString>,
            lib: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.bin {
                    Some(v) => std::env::set_var("NIMVAULT_BIN", v),
                    None => std::env::remove_var("NIMVAULT_BIN"),
                }
                match &self.lib {
                    Some(v) => std::env::set_var("NIMVAULT_LIB", v),
                    None => std::env::remove_var("NIMVAULT_LIB"),
                }
            }
        }
        let _restore = RestoreEnv {
            bin: std::env::var_os("NIMVAULT_BIN"),
            lib: std::env::var_os("NIMVAULT_LIB"),
        };

        let so = PathBuf::from("/home/rgoswami/Git/Github/Tools/nimvault/lib/libnimvault.so");
        if !so.is_file() {
            return; // skip without buildLib
        }
        // Prefer explicit path before any OnceLock load in this process.
        std::env::set_var("NIMVAULT_LIB", so.as_os_str());
        assert!(
            crate::inproc::lib_loaded(),
            "libnimvault must load from {}",
            so.display()
        );
        let ver = crate::inproc::lib_version().unwrap_or_default();
        assert!(
            ver.contains("0.4") || ver.contains("lib"),
            "unexpected lib version {ver}"
        );

        // Direct symbol path (no session) must bind seal/add.
        let probe = crate::inproc::try_inproc(
            &["seal".into()],
            Path::new("/nonexistent/nv_probe_repo_xyz"),
        );
        assert!(
            probe.is_some(),
            "try_inproc(seal) must be Some when full ABI lib is loaded (got None => CLI fallback)"
        );

        let scratch = std::env::temp_dir().join(format!("nv_mcp_inproc_ev_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".vault")).unwrap();
        std::fs::write(
            scratch.join(".vault/config"),
            "recipient = test-no-such-key@invalid\n",
        )
        .unwrap();
        let secret = scratch.join("secret.txt");
        std::fs::write(&secret, "mcp-inproc-evidence\n").unwrap();

        let trap = scratch.join("trap_nimvault.sh");
        std::fs::write(&trap, "#!/bin/sh\necho TRAP_CLI_SPAWNED >&2\nexit 99\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&trap).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&trap, perms).unwrap();
        }

        std::env::set_var("NIMVAULT_BIN", trap.as_os_str());

        let session = crate::session::Session::new();
        let repo = Some(scratch.to_string_lossy().into_owned());

        // Unknown op falls through to CLI trap — proves trap would fire if used.
        let miss = run_nimvault_session(&session, &["__not_a_real_op__".into()], &repo)
            .await
            .expect("session returns even on trap");
        assert!(
            !miss.ok && miss.stderr.contains("TRAP_CLI_SPAWNED"),
            "trap must run for unknown op; got ok={} stderr={}",
            miss.ok,
            miss.stderr
        );

        // list/status/seal/add must hit inproc (trap never runs).
        for args in [
            vec!["list".into()],
            vec!["status".into()],
            vec!["seal".into()],
            vec![
                "add".into(),
                secret.to_string_lossy().into_owned(),
                "--no-gitignore".into(),
            ],
        ] {
            // Pre-check: inproc must claim the op (MCP session uses same try_inproc).
            let direct = crate::inproc::try_inproc(&args, &scratch);
            assert!(
                direct.is_some(),
                "try_inproc({:?}) returned None — CLI would be used",
                args.first()
            );
            let o = run_nimvault_session(&session, &args, &repo)
                .await
                .expect("session");
            let blob = format!("{}{}", o.stdout, o.stderr);
            assert!(
                !blob.contains("TRAP_CLI_SPAWNED"),
                "op {:?} must not spawn CLI when lib loaded; output={blob}",
                args.first()
            );
        }

        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// The CLI must see the resolved directory even when it is not the git toplevel.
    #[tokio::test]
    async fn spawn_pins_vault_repo_env() {
        let _g = ENV_LOCK.lock().await;
        let prev_bin = std::env::var_os("NIMVAULT_BIN");
        let scratch = std::env::temp_dir().join(format!("nv_mcp_vault_env_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".vault")).unwrap();
        let script = scratch.join("nv.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$NIMVAULT_VAULT_REPO\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        std::env::set_var("NIMVAULT_BIN", &script);
        let o = run_nimvault_in(&["status".into()], &scratch)
            .await
            .expect("stub");
        if let Some(v) = prev_bin {
            std::env::set_var("NIMVAULT_BIN", v);
        } else {
            std::env::remove_var("NIMVAULT_BIN");
        }
        let got = o.stdout.trim();
        let expect = scratch.canonicalize().unwrap();
        assert_eq!(Path::new(got), expect, "stdout={}", o.stdout);
        assert!(o.ok, "stderr={}", o.stderr);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn chmod_exec(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    struct EnvRestore {
        keys: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvRestore {
        fn capture(keys: &[&'static str]) -> Self {
            Self {
                keys: keys.iter().map(|k| (*k, std::env::var_os(k))).collect(),
            }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in &self.keys {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[tokio::test]
    async fn child_drops_preload_and_keeps_dash_args() {
        let _g = ENV_LOCK.lock().await;
        let _env = EnvRestore::capture(&[
            "NIMVAULT_BIN",
            "LD_PRELOAD",
            "LD_AUDIT",
            "DYLD_INSERT_LIBRARIES",
            "PROXYCHAINS_CONF_FILE",
        ]);
        let scratch = std::env::temp_dir().join(format!("nv_mcp_scrub_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".vault")).unwrap();
        let script = scratch.join("nv.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
printf 'PRE=%s\\n' \"${LD_PRELOAD-}\"\n\
printf 'AUD=%s\\n' \"${LD_AUDIT-}\"\n\
printf 'DY=%s\\n' \"${DYLD_INSERT_LIBRARIES-}\"\n\
printf 'PX=%s\\n' \"${PROXYCHAINS_CONF_FILE-}\"\n\
printf 'NI=%s\\n' \"${NIMVAULT_NONINTERACTIVE-}\"\n\
printf 'ARGS\\n'\n\
for a in \"$@\"; do printf '%s\\n' \"$a\"; done\n",
        )
        .unwrap();
        chmod_exec(&script);
        std::env::set_var("NIMVAULT_BIN", &script);
        std::env::set_var("LD_PRELOAD", "libevil.so");
        std::env::set_var("LD_AUDIT", "libaudit.so");
        std::env::set_var("DYLD_INSERT_LIBRARIES", "libevil.dylib");
        std::env::set_var("PROXYCHAINS_CONF_FILE", "/tmp/proxychains.conf");
        let o = run_nimvault_in(
            &[
                "add".into(),
                "--no-gitignore".into(),
                "--".into(),
                "--public-only".into(),
            ],
            &scratch,
        )
        .await
        .expect("stub");
        let text = format!("{}{}", o.stdout, o.stderr);
        assert!(text.contains("PRE=\n"), "{text}");
        assert!(text.contains("AUD=\n"), "{text}");
        assert!(text.contains("DY=\n"), "{text}");
        assert!(text.contains("PX=\n"), "{text}");
        assert!(text.contains("NI=1\n"), "{text}");
        assert!(text.contains("--public-only\n"), "{text}");
        assert!(!text.contains("libevil"), "{text}");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn child_timeout_kills_process() {
        let _g = ENV_LOCK.lock().await;
        let _env = EnvRestore::capture(&["NIMVAULT_BIN"]);
        let scratch = std::env::temp_dir().join(format!("nv_mcp_kill_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".vault")).unwrap();
        let pidfile = scratch.join("pid");
        let script = scratch.join("nv.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$1\"\nexec sleep 30\n",
        )
        .unwrap();
        chmod_exec(&script);
        std::env::set_var("NIMVAULT_BIN", &script);
        let started = std::time::Instant::now();
        let err = run_nimvault_in_timeout(
            &[pidfile.to_string_lossy().into_owned()],
            &scratch,
            Duration::from_secs(1),
        )
        .await
        .expect_err("sleep must time out");
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(8), "hung");
        let pid = std::fs::read_to_string(&pidfile).expect("pidfile");
        let mut dead = false;
        for _ in 0..20 {
            let status = std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            dead = status.map(|s| !s.success()).unwrap_or(true);
            if dead {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(dead, "pid {pid} still alive");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn child_output_cap_kills_process() {
        let _g = ENV_LOCK.lock().await;
        let _env = EnvRestore::capture(&["NIMVAULT_BIN"]);
        let scratch = std::env::temp_dir().join(format!("nv_mcp_cap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".vault")).unwrap();
        let script = scratch.join("nv.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nexec python3 -c 'import sys,time; sys.stdout.write(\"A\"*2000000); sys.stdout.flush(); time.sleep(60)'\n",
        )
        .unwrap();
        chmod_exec(&script);
        std::env::set_var("NIMVAULT_BIN", &script);
        let started = std::time::Instant::now();
        let err = run_nimvault_in(&["status".into()], &scratch)
            .await
            .expect_err("oversized output");
        assert!(err.contains("exceeded"), "{err}");
        assert!(!err.contains("AAAA"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10), "hung");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn audit_hides_recipient_value() {
        let _g = ENV_LOCK.lock().await;
        let _env = EnvRestore::capture(&["NIMVAULT_BIN", "NIMVAULT_MCP_AUDIT_LOG"]);
        let scratch = std::env::temp_dir().join(format!("nv_mcp_audit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".vault")).unwrap();
        let script = scratch.join("nv.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        chmod_exec(&script);
        let log = scratch.join("audit.log");
        std::env::set_var("NIMVAULT_BIN", &script);
        std::env::set_var("NIMVAULT_MCP_AUDIT_LOG", &log);
        let session = crate::session::Session::new();
        let repo = Some(scratch.to_string_lossy().into_owned());
        let secret = "recipient-should-not-leak";
        run_nimvault_session(
            &session,
            &["status".into(), format!("--recipient={secret}")],
            &repo,
        )
        .await
        .expect("stub");
        let body = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(body.contains("--recipient=<set>"), "{body}");
        assert!(!body.contains(secret), "{body}");
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
