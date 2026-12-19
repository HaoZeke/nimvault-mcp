//! In-process nimvault via libnimvault.so (dlopen). CLI fallback when missing.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

use libloading::Library;

type NimMainFn = unsafe extern "C" fn();
type NvFreeFn = unsafe extern "C" fn(*mut c_void);
type NvLastErrorFn = unsafe extern "C" fn() -> *const c_char;
type NvVersionFn = unsafe extern "C" fn() -> *const c_char;
type NvRR = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_char;
type NvUnseal = unsafe extern "C" fn(*const c_char, *const c_char, c_int) -> *mut c_char;
type NvAdd =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, c_int) -> *mut c_char;
type NvMv =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *const c_char) -> *mut c_char;
type NvScan = unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> *mut c_char;
type NvRotate = unsafe extern "C" fn(*const c_char, *const c_char, c_int) -> *mut c_char;

struct LibApi {
    _lib: Library,
    free: NvFreeFn,
    last_error: NvLastErrorFn,
    version: NvVersionFn,
    list: Option<NvRR>,
    status: Option<NvRR>,
    seal: Option<NvRR>,
    unseal: Option<NvUnseal>,
    add: Option<NvAdd>,
    add_dir: Option<NvAdd>,
    remove3:
        Option<unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> *mut c_char>,
    mv: Option<NvMv>,
    scan: Option<NvScan>,
    who: Option<NvRR>,
    check: Option<NvRR>,
    doctor: Option<NvRR>,
    rotate: Option<NvRotate>,
}

struct WorkerReq {
    args: Vec<String>,
    workdir: PathBuf,
    reply: mpsc::SyncSender<Option<(bool, String, String)>>,
}

struct WorkerHandle {
    version: Option<String>,
    tx: mpsc::Sender<WorkerReq>,
}

static WORKER: OnceLock<Option<WorkerHandle>> = OnceLock::new();

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("NIMVAULT_LIB") {
        v.push(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.join("libnimvault.so"));
            v.push(dir.join("../lib/libnimvault.so"));
        }
    }
    v.push(PathBuf::from("lib/libnimvault.so"));
    if let Ok(h) = std::env::var("HOME") {
        v.push(PathBuf::from(&h).join(".local/lib/libnimvault.so"));
        v.push(PathBuf::from(&h).join("Git/Github/Tools/nimvault/lib/libnimvault.so"));
    }
    v.push(PathBuf::from("/usr/local/lib/libnimvault.so"));
    v
}

fn load_on_worker() -> Option<LibApi> {
    for path in candidates() {
        if !path.is_file() {
            continue;
        }
        let lib = match unsafe { Library::new(&path) } {
            Ok(l) => l,
            Err(_) => continue,
        };
        unsafe {
            let Ok(free) = lib.get::<NvFreeFn>(b"nv_free\0") else {
                continue;
            };
            let Ok(last_error) = lib.get::<NvLastErrorFn>(b"nv_last_error\0") else {
                continue;
            };
            let Ok(version) = lib.get::<NvVersionFn>(b"nv_version\0") else {
                continue;
            };
            // libnimvault is built with Nim `--app:lib --noMain`; initialize the
            // Nim runtime once on the dedicated worker thread before any nv_* call.
            if let Ok(nim_main) = lib.get::<NimMainFn>(b"NimMain\0") {
                nim_main();
            }
            let list = lib.get::<NvRR>(b"nv_list\0").ok().map(|s| *s);
            let status = lib.get::<NvRR>(b"nv_status\0").ok().map(|s| *s);
            let seal = lib.get::<NvRR>(b"nv_seal\0").ok().map(|s| *s);
            let unseal = lib.get::<NvUnseal>(b"nv_unseal\0").ok().map(|s| *s);
            let add = lib.get::<NvAdd>(b"nv_add\0").ok().map(|s| *s);
            let add_dir = lib.get::<NvAdd>(b"nv_add_dir\0").ok().map(|s| *s);
            let remove3 = lib
                .get::<unsafe extern "C" fn(
                    *const c_char,
                    *const c_char,
                    *const c_char,
                ) -> *mut c_char>(b"nv_remove\0")
                .ok()
                .map(|s| *s);
            let mv = lib.get::<NvMv>(b"nv_mv\0").ok().map(|s| *s);
            let scan = lib.get::<NvScan>(b"nv_scan\0").ok().map(|s| *s);
            let who = lib.get::<NvRR>(b"nv_who\0").ok().map(|s| *s);
            let check = lib.get::<NvRR>(b"nv_check\0").ok().map(|s| *s);
            let doctor = lib.get::<NvRR>(b"nv_doctor\0").ok().map(|s| *s);
            let rotate = lib.get::<NvRotate>(b"nv_rotate\0").ok().map(|s| *s);
            return Some(LibApi {
                free: *free,
                last_error: *last_error,
                version: *version,
                list,
                status,
                seal,
                unseal,
                add,
                add_dir,
                remove3,
                mv,
                scan,
                who,
                check,
                doctor,
                rotate,
                _lib: lib,
            });
        }
    }
    None
}

fn worker() -> Option<&'static WorkerHandle> {
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<WorkerReq>();
            let (init_tx, init_rx) = mpsc::sync_channel::<Option<Option<String>>>(1);
            let spawned = std::thread::Builder::new()
                .name("libnimvault".into())
                .spawn(move || {
                    let Some(api) = load_on_worker() else {
                        let _ = init_tx.send(None);
                        return;
                    };
                    let ver = unsafe {
                        let p = (api.version)();
                        if p.is_null() {
                            None
                        } else {
                            Some(CStr::from_ptr(p).to_string_lossy().into_owned())
                        }
                    };
                    let _ = init_tx.send(Some(ver));
                    while let Ok(req) = rx.recv() {
                        let res = dispatch(&api, &req.args, &req.workdir);
                        let _ = req.reply.send(res);
                    }
                });
            if spawned.is_err() {
                return None;
            }
            let version = init_rx.recv().ok()??;
            Some(WorkerHandle { version, tx })
        })
        .as_ref()
}

pub fn lib_loaded() -> bool {
    worker().is_some()
}

pub fn lib_version() -> Option<String> {
    worker()?.version.clone()
}

fn take(api: &LibApi, ptr: *mut c_char) -> (bool, String, String) {
    if ptr.is_null() {
        let err = unsafe { (api.last_error)() };
        let msg = if err.is_null() {
            "libnimvault error".into()
        } else {
            unsafe { CStr::from_ptr(err).to_string_lossy().into_owned() }
        };
        return (false, String::new(), msg);
    }
    let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
    unsafe {
        (api.free)(ptr as *mut c_void);
    }
    (true, s, String::new())
}

const INPROC_TIMEOUT: Duration = Duration::from_secs(600);

struct Parsed<'a> {
    op: &'a str,
    recipient: &'a str,
    force: bool,
    rekey: bool,
    no_gitignore: bool,
    allow_unsigned: bool,
    positionals: Vec<&'a str>,
}

/// Flags before `--` are options. Tokens after `--` are paths, even when they
/// start with `-`. None means the argv is not a shape this ABI understands.
fn parse_invocation(args: &[String]) -> Option<Parsed<'_>> {
    let op = args.first()?.as_str();
    let mut i = 1usize;
    let mut ended = false;
    let mut recipient = "";
    let mut force = false;
    let mut rekey = false;
    let mut no_gitignore = false;
    let mut allow_unsigned = false;
    let mut positionals = Vec::new();
    while i < args.len() {
        let a = args[i].as_str();
        if !ended && a == "--" {
            ended = true;
            i += 1;
            continue;
        }
        if !ended {
            if let Some(v) = a.strip_prefix("--recipient=") {
                recipient = v;
                i += 1;
                continue;
            }
            if a == "--recipient" {
                recipient = args.get(i + 1)?.as_str();
                i += 2;
                continue;
            }
            if a == "--force" {
                force = true;
                i += 1;
                continue;
            }
            if a == "--rekey" {
                rekey = true;
                i += 1;
                continue;
            }
            if a == "--no-gitignore" {
                no_gitignore = true;
                i += 1;
                continue;
            }
            if a == "--allow-unsigned" {
                allow_unsigned = true;
                i += 1;
                continue;
            }
            if a.starts_with('-') {
                return None;
            }
        }
        positionals.push(a);
        i += 1;
    }
    if recipient.starts_with('-') || recipient.contains(['\n', '\r', '\0', '\t']) {
        return None;
    }
    Some(Parsed {
        op,
        recipient,
        force,
        rekey,
        no_gitignore,
        allow_unsigned,
        positionals,
    })
}

/// Map CLI-style argv (first token = op) to in-process call. None => use CLI spawn.
pub fn try_inproc(args: &[String], workdir: &Path) -> Option<(bool, String, String)> {
    let w = worker()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    w.tx
        .send(WorkerReq {
            args: args.to_vec(),
            workdir: workdir.to_path_buf(),
            reply: reply_tx,
        })
        .ok()?;
    match reply_rx.recv_timeout(INPROC_TIMEOUT) {
        Ok(v) => v,
        Err(mpsc::RecvTimeoutError::Timeout) => Some((
            false,
            String::new(),
            format!(
                "libnimvault timed out after {}s",
                INPROC_TIMEOUT.as_secs()
            ),
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
    }
}

fn dispatch(api: &LibApi, args: &[String], workdir: &Path) -> Option<(bool, String, String)> {
    let parsed = parse_invocation(args)?;
    let repo = CString::new(workdir.to_string_lossy().as_bytes()).ok()?;
    let rec = CString::new(parsed.recipient).ok()?;
    let positional = |n: usize| -> Option<CString> {
        CString::new(parsed.positionals.get(n)?.to_owned()).ok()
    };

    let ptr = unsafe {
        match parsed.op {
            "list" => {
                let f = api.list?;
                f(repo.as_ptr(), rec.as_ptr())
            }
            "status" => {
                let f = api.status?;
                f(repo.as_ptr(), rec.as_ptr())
            }
            "seal" => {
                // nv_seal has no force argument. A full reseal goes to the CLI.
                if parsed.force {
                    return None;
                }
                let f = api.seal?;
                f(repo.as_ptr(), rec.as_ptr())
            }
            "unseal" => {
                let f = api.unseal?;
                let allow: c_int = if parsed.allow_unsigned { 1 } else { 0 };
                f(repo.as_ptr(), rec.as_ptr(), allow)
            }
            "add" => {
                let f = api.add?;
                let p = positional(0)?;
                let ng: c_int = if parsed.no_gitignore { 1 } else { 0 };
                f(repo.as_ptr(), p.as_ptr(), rec.as_ptr(), ng)
            }
            "add-dir" => {
                let f = api.add_dir?;
                let p = positional(0)?;
                let ng: c_int = if parsed.no_gitignore { 1 } else { 0 };
                f(repo.as_ptr(), p.as_ptr(), rec.as_ptr(), ng)
            }
            "rm" | "remove" => {
                let f = api.remove3?;
                let p = positional(0)?;
                f(repo.as_ptr(), p.as_ptr(), rec.as_ptr())
            }
            "mv" => {
                let f = api.mv?;
                let old = positional(0)?;
                let newp = positional(1)?;
                f(repo.as_ptr(), old.as_ptr(), newp.as_ptr(), rec.as_ptr())
            }
            "scan" => {
                let f = api.scan?;
                let path = parsed.positionals.first().copied().unwrap_or("");
                let p = CString::new(path).ok()?;
                f(repo.as_ptr(), p.as_ptr(), rec.as_ptr())
            }
            "who" => {
                let f = api.who?;
                f(repo.as_ptr(), rec.as_ptr())
            }
            "check" => {
                let f = api.check?;
                f(repo.as_ptr(), rec.as_ptr())
            }
            "doctor" => {
                let f = api.doctor?;
                f(repo.as_ptr(), rec.as_ptr())
            }
            "rotate" => {
                let f = api.rotate?;
                let rekey: c_int = if parsed.rekey { 1 } else { 0 };
                f(repo.as_ptr(), rec.as_ptr(), rekey)
            }
            _ => return None,
        }
    };
    Some(take(api, ptr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn dash_path_after_end_of_options_stays_positional() {
        let args = vec![
            "add".into(),
            "--recipient=ABCD".into(),
            "--no-gitignore".into(),
            "--".into(),
            "--public-only".into(),
        ];
        let p = parse_invocation(&args).expect("parse");
        assert_eq!(p.op, "add");
        assert_eq!(p.recipient, "ABCD");
        assert!(p.no_gitignore);
        assert_eq!(p.positionals, vec!["--public-only"]);
        assert!(parse_invocation(&["add".into(), "--not-a-real-flag".into()]).is_none());
        assert!(
            parse_invocation(&["unseal".into(), "--recipient=--allow-unsigned".into()]).is_none()
        );
        let legacy_args = vec![
            "add".into(),
            "/tmp/secret.txt".into(),
            "--no-gitignore".into(),
        ];
        let legacy = parse_invocation(&legacy_args).expect("legacy argv");
        assert_eq!(legacy.positionals, vec!["/tmp/secret.txt"]);
        assert!(legacy.no_gitignore);
        assert_eq!(legacy.recipient, "");
    }

    #[test]
    fn try_inproc_unknown_op_is_none_or_err() {
        // Without lib, None; with lib, unknown op returns None (CLI fallback).
        let r = try_inproc(&["not-a-real-op".into()], Path::new("/tmp"));
        assert!(r.is_none(), "unknown op must not claim inproc success");
    }

    #[test]
    fn try_inproc_bad_repo_errors_without_panic() {
        let lib = std::env::var("NIMVAULT_LIB")
            .ok()
            .filter(|p| Path::new(p).is_file());
        if lib.is_none()
            && !Path::new("/home/rgoswami/Git/Github/Tools/nimvault/lib/libnimvault.so").is_file()
        {
            return; // skip if no .so in CI without buildLib
        }
        if lib.is_none() {
            std::env::set_var(
                "NIMVAULT_LIB",
                "/home/rgoswami/Git/Github/Tools/nimvault/lib/libnimvault.so",
            );
        }
        // Reset OnceLock not possible; rely on env set before first load in this process.
        let r = try_inproc(
            &["list".into()],
            Path::new("/nonexistent/nimvault_lib_test_repo"),
        );
        if let Some((ok, _o, err)) = r {
            assert!(!ok, "bad repo must fail");
            assert!(!err.is_empty(), "error text required");
        }
    }
}
