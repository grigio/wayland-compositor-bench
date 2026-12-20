# AGENTS.md

Rust/GTK4 benchmark for a live Wayland session on Linux and FreeBSD. Usage,
options and measurement model belong in `README.md` and `DESIGN.md`; keep this
file to working rules that are not obvious from them.

## Invariants

- Keep Linux and FreeBSD both building. Platform code is selected with
  `#[cfg(target_os = "linux")]` / `"freebsd"`; shared types, the UI and the JSON
  schema stay platform-neutral. FreeBSD code must use native interfaces
  (`sysctl`, `libprocstat`, `libkvm`, `libdrm`, ACPI), never `/proc` or `/sys`.
- Missing metrics are not zero. Linux-only metrics serialize as `null` on
  FreeBSD and render as unavailable/`n/a`. Keep the one-binary design without a
  helper daemon or runtime scripting layer.
- Preserve `SCHEMA_VERSION = 3` and old v3 result files. New result fields must
  be optional/defaulted; `tests/fixtures/v3-missing-other-cpu.json` guards
  backward compatibility.
- Put documentation with its audience: user-facing behavior in `README.md`,
  architecture and measurement details in `DESIGN.md`, notable changes in
  `CHANGELOG.md`. Do not duplicate those docs here.
- Comments should explain constraints or why a workaround exists, not restate
  code.

## Verify

Before finishing, run:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked
```

`cargo test` is headless and safe. On FreeBSD, Linux-only `cfg` branches are not
compiled locally, so review them manually; CI is the cross-platform compile
check. Keep platform backends in `src/proc.rs` (Linux) and
`src/proc/freebsd.rs` (FreeBSD), with paired `cfg` implementations in shared
modules.
