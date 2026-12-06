---
name: cross-platform-cli
description: Keep CLI code working on every Linux distro, Termux and Windows
version: 1.0.0
metadata:
  d-agent:
    category: engineering
    tags: [platform, linux, termux, windows, portability]
---

# Cross-Platform CLI

## When to Use
Use when adding a command, shell call, path, file write, signal handler or
installer step that must run on glibc and musl Linux, Android/Termux and
Windows. Also use when a bug report says "works on my machine".

## Procedure
1. **Find the real platform split.** Run `d-agent doctor` and the
   `system_info` tool. Note OS, arch, shell and whether this is Termux
   (`TERMUX_VERSION` is set). Do not infer from a path looking odd.
2. **Never assume bash.** `bash -lc` is common but absent on Alpine, distroless
   images and some Termux installs. Prefer the repository helper
   (`util::shell_command_line`) that picks `bash -lc`, falls back to `sh -c`,
   and uses PowerShell on Windows. If you write a new caller, reuse it.
3. **Paths.** Use `Path`/`PathBuf` and `join`; never concatenate with `/`.
   Compare paths after canonicalization, not as strings. Treat the `\\?\`
   prefix on Windows as normal. Remember Android storage is
   `/data/data/com.termux/files/home` — relative paths and `~` handling must
   not depend on `/home`.
4. **Line endings and encoding.** Write text with `\n` and let git handle
   checkout conversion. Read files as bytes when they may be UTF-16 (Windows
   logs) and decode explicitly. Never index a string by bytes when it may hold
   non-ASCII; use `chars()` or a display-width helper.
5. **Processes and signals.** `child.kill()` is not a tree kill on Windows.
   Avoid relying on signals for correctness; make cleanup idempotent so a
   dropped handle leaves no lock or partial file. Use `atomic_write`-style
   temp-then-rename, and on Windows retry rename once (antivirus holds
   handles).
6. **Permissions.** Termux cannot read arbitrary `/sdcard` paths without
   `termux-setup-storage`; report the missing permission instead of retrying.
   Windows has no executable bit, so detect commands by extension and `PATH`.
7. **Verify on more than one target.** Minimum: `cargo test --all` plus one
   shell smoke run. Check the platform branches you touched by reading them;
   CI on one OS does not exercise the other.
8. **Document the constraint** next to the code with one line explaining why
   the fallback exists. Future readers delete workarounds that look redundant.

## Pitfalls
- `std::env::consts::OS` is `linux` on Termux; gate Android behavior on
  `TERMUX_VERSION`, not on the OS name.
- `dirs::home_dir()` can be empty in containers. Fall back to `.` and keep
  going instead of panicking.
- `/tmp` exists on Termux but is small and cleared; use the state directory for
  anything that must survive.
- PowerShell treats `;` and quoting differently: pass one `-Command` string,
  never a chain of shell fragments.
