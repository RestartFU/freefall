# freefall

Unofficial Linux and Android client for Skydive.

## Repository structure

- `src/main.rs` and `src/options.rs` define the CLI. `src/protocol.rs` owns Codex authentication, signaling, wire messages and traces. `src/session.rs` handles both peers and dispatches commands.
- `src/native.rs` manages the local WebRTC process. `src/browser.rs` serves the embedded `src/ui.html` controls and the Chrome peer over loopback.
- `src/bin/freefall-rtc/` implements H.264, Opus and the negotiated channel. `src/bin/freefall-wayland.rs` provides persistent input devices scoped to the selected compositor.
- `src/opencode.rs` runs requests through the `opencode` CLI instead of Skydive. It serves one desktop tool over loopback MCP and feeds the same `Backend` commands.
- `src/discord.rs` follows the user's Discord mute state over its local RPC socket and drives the microphone gate.
- `src/backend/` owns capture and input. `src/renderer.rs` keeps Cairo and Pango on a rendering thread. `src/ink.rs` draws on the sandbox or the transparent Wayland layer in `src/overlay.rs`.
- `docs/protocol.md` records observed service behavior. The Rust acceptance drivers under `examples/` (`headless`, `ui_lifecycle`, `voice` and `replay`) exercise the compiled binaries on private Wayland, Chrome and audio sessions. `examples/replay.rs` is restricted to private headless Sway.
- `flake.nix`, `justfile` and `.envrc` provide the Nix development shell, package and test recipes. Enter the shell at the checkout root to prepare the patched SCTP crate before calling Cargo.

## Invariants

- Keep OAuth data, raw traces, recordings, virtual environments and proprietary app archives out of Git.
- Pair `transport.dcid = 0` with an ordered, pre-negotiated SCTP channel with ID 0 and an empty label. The private SCTP patch assumes this channel exists. Retain the early-message regression test on dependency updates.
- Give every client event an `event_id` and `type`. Execute each ready command once. Result timestamps are integer monotonic microseconds.
- Keep `computer.text` for typing and `computer.ink` for drawing. On Hyprland, described Super shortcuts are shared by default unless disabled via `--no-hyprland-bindings`, `--bar`, or `session.json`.
- Keep unit tests offline and credential-free. The private compositor tests must never use the host input daemon or microphone.

## Running checks

```sh
direnv exec . just check
```

Use `just test-headless` for Wayland, `just test-ui` for the control page and `just test-audio` for audio loopback. `just test-live` and UI tests with `--live` start metered sessions.
