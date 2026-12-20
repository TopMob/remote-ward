# Remote-Ward

Follow explicit user instructions and more specific project guidance. Work autonomously within the requested scope and stop at the requested checkpoint. For review-only tasks, report findings and leave the implementation unchanged.

## Find context efficiently

- Start with the relevant section of `readme.md` for operating instructions and `.github/workflows/windows.yml` for CI. Use `roadmap.md` for plans and `docs/implementation-report.md` for historical decisions. Verify current behavior against the owning code, manifests and `Cargo.lock`.
- Follow the relevant symbol through its callers. Batch independent lookups, filter logs and reuse findings while the inputs are current. Update the existing guide briefly when changing a documented contract or workflow.
- All paths below are relative to `crates/`. Start with the owner of the behavior.

| Area | Entry points |
| --- | --- |
| Launcher, HUD, settings | `client-app/src/launcher.rs`, `launcher/hud.rs`, `launcher/settings.rs`, `theme.rs`, `config.rs` under `client-app/src/` |
| Client session, input and rendering | `client-app/src/app.rs` and its `app/` modules, `shortcuts.rs`, `decoder.rs`, `renderer.rs`, `egui_painter.rs` |
| Embedded and standalone host | `host-server/src/server.rs` and its `server/` modules for control, session setup, supervision and discovery |
| Wire format and delivery | `core-protocol/src/` for messages and packets, `core-transport/src/` for secure sockets, pacing, recovery and congestion |
| Desktop capture, encoding and input | `host-capture/`, `host-encode/`, `host-input/` |
| Audio and clipboard | Shared logic in `host-server/src/audio.rs`, `audio_capture.rs` and `clipboard.rs`. Host virtual mic in `host-server/src/mic_output.rs`, client playback in `client-app/src/audio_player.rs` |

## Implementation

- Use stable Rust with the repository's `rust-toolchain.toml`, Windows MSVC target and workspace MSRV from `Cargo.toml`. Check official documentation for unresolved version or platform behavior. Avoid unrelated upgrades and new dependencies without a concrete need.
- Keep code modular and names descriptive. Avoid placeholders and unrelated refactors. Omit optional comments and docstrings unless requested. Preserve directives, license notices and safety documentation for unsafe Windows calls.
- Trace changes affecting the wire format through both peers. Preserve bincode variant indices, packet size bounds, session checks and opt-in behavior. Document compatibility requirements for protocol changes.
- Keep blocking device, disk and clipboard operations off latency-sensitive paths. Bound queues, handle errors at external boundaries and verify cancellation, reconnection and release of held input where relevant.
- Preserve user settings and secrets. Keep tokens, clipboard contents and local configuration out of logs, reports and Git. Use isolated data for migrations or destructive operations.

## Verification

- Review the affected diff once when ready. Run the smallest useful check for a concrete uncertainty after related edits. For example, use `cargo test --locked -p host-server --lib audio` for audio logic. Preserve existing tests and checks. Repeat only when inputs change or a result is inconclusive.
- Reserve broad runs for explicit requests or required gates. Windows CI runs these commands from the repository root.

  ```powershell
  cargo fmt --all -- --check
  cargo clippy --locked --workspace --all-targets -- -D warnings
  cargo test --locked --workspace --lib
  ```

- Building from source needs MSVC C++ tools, a Windows SDK and CMake for libopus. Use `scripts/build-release.bat --workspace` for a release build and `scripts/package.bat` for packaging when requested.
- Consult `readme.md` before hardware or end-to-end checks. The ignored client loopback stress test captures the current desktop and needs the host stopped. Run physical input tests only on an isolated test desktop. Keep driver installation, display changes and real clipboard writes out of routine verification.
- For HUD work, check changing metrics, long Russian states, narrow logical widths, DPI scaling, keyboard focus and input capture on open and close. Distinguish isolated layout tests from a live D3D11 session.

## Git and communication

- Check branch and working tree first. Stay on the current branch and preserve unrelated edits, including staged work. Check status and the staged diff before each commit. Stage only owned files or hunks. Exclude secrets, caches, local settings and build outputs.
- Commit each coherent unit when ready, before moving on. Use concise English commit messages. At task end, push your commits once to the same branch on `origin` and verify the remote tip matches local HEAD. Never force-push. If blocked, preserve local work and explain why.
- Respond in Russian. Match the existing language of user-facing text and documentation. Use English for identifiers and new technical documents unless project conventions specify otherwise. Report key results, checks run or deferred, limitations, commits and push status. Separate observed results from code review and proposals.
