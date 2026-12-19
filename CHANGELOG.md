# Changelog
## 0.3.9

- Block CLI flag injection, confine vault paths, bound and reap child processes, and harden atomic writes
- Harden CI workflow permissions, version validation, publish flags, and Ubuntu 26.04 package setup

## 0.3.8

- status, who, check, and doctor return JSON
- rotate takes an explicit rekey flag; add, seal, and rotate results omit file bodies
- setup leaves an existing client entry in place
- CLI spawns set NIMVAULT_VAULT_REPO to the resolved vault directory

## 0.3.7

- Tool results are shape and size only (agent_view on every egress)
- Scan path must stay under repo_path; catalog pin matches 0.3.6+
- Publish jobs fail when a token is present but dead

## 0.3.6

- Release build step uses bash on every OS so the cargo retry loop is not
  PowerShell on Windows
- Matrix fail-fast is off so one OS cannot cancel the others

## 0.3.5

- Windows release-asset version smoke on a schedule
- 2026-09 survey revisit (official Vault MCP returns secret values)
- Marketplace pin to current main; drop a machine-local clone path
- Release builds retry cargo fetch on transient crates.io resets

## 0.3.4

- CLI identity probe: real nimvault --version; doctor no longer dumps cligen help
- nimvault_version reports MCP + CLI path/version + libnimvault

## 0.3.3

- Windows release build: gate UDS `serve` on `cfg(unix)` (stdio MCP works everywhere)
- Completes multi-arch matrix including `x86_64-pc-windows-msvc`

## 0.3.2

- Route every vault op through libnimvault when loaded (CLI fallback only if missing)
- MCP session trap test: seal/add do not spawn nimvault CLI with library present
- Prefer nimvault CLI ≥ 0.4.2 + `nimble buildLib` / `NIMVAULT_LIB` for in-process path
- TRANSPORTS.md Tier D documents full inproc-first MCP surface

## 0.3.1

- Prior 0.3.x line (doctor, multi-arch releases, sticky session, UDS serve)

## 0.1.6

- `docs/ARCHITECTURE.md` MCP SE design; `docs/INTEGRATIONS.md` pass/KeePassXC/Enpass
- `policy` module; server is thin adapter; unit tests on policy
- Doctor reports pass/keepassxc-cli presence (import is file pipeline, not secret egress)


## 0.1.5

- Full CLI parity (`mv`), repo walk-up discovery, `nimvault_resolve_repo`
- `NIMVAULT_MCP_READ_ONLY` hard lock + optional audit log
- `docs/SURVEY.md` landscape vs Vault/1Password/sops MCP
- Never exposes vaulted file bodies to the model

## 0.1.3

- GitHub Release multi-arch assets published; doctor points at /releases/latest
- Assert install paths (curl tarball) in doctor output

## 0.1.2

- `nimvault_doctor` tool + `nimvault-mcp doctor` CLI for install/readiness guidance
- Rich MCP `ServerInfo` instructions for agents without prior context
- Errors for missing CLI append install steps (CLI + MCP + Grok plugin + releases URL)
- `NIMVAULT_DEFAULT_REPO`, client-specific `setup --client=…`
- GitHub Actions: CI + tag `v*` multi-arch Release assets (binstall/npm install)

## 0.1.1

- Fast status notes for nimvault CLI 0.4.1+

## 0.1.0

- Initial MCP tools and Grok plugin manifest
