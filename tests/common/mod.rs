use std::path::PathBuf;

/// Built `nimvault-mcp` binary, resolved via Cargo's `CARGO_BIN_EXE_nimvault-mcp`
/// with a `current_exe()` sibling fallback.
pub fn mcp_bin() -> PathBuf {
    if let Some(p) = option_env!("CARGO_BIN_EXE_nimvault-mcp") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return pb;
        }
    }
    let mut exe = std::env::current_exe().expect("current_exe");
    exe.pop();
    if exe.file_name().and_then(|s| s.to_str()) == Some("deps") {
        exe.pop();
    }
    exe.push(format!("nimvault-mcp{}", std::env::consts::EXE_SUFFIX));
    exe
}
