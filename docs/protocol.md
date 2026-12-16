# Skydive protocol notes

These notes describe what freefall has exercised against the undocumented service. The initial reference was the macOS Skydive client build `26.1213.1002518`. Treat payloads and capabilities as version-dependent.

## Signaling

The Rust controller reads the signed-in Codex account, posts JSON to `https://chatgpt.com/realtime/sd` with bearer authentication and the ChatGPT account ID, and passes the answer SDP to the peer. It does not follow redirects. `--probe` checks account access separately without signaling a session.

Both transports share the same Rust command loop. The native worker reads length-prefixed JSON and JPEG on stdin and emits JSON lines on stdout. The optional Chrome page uses a loopback WebSocket for frames and events. Its connection ID allows one same-origin offer while the socket is active. A disconnect cancels pending signaling, releases held input and clears the overlay.

An abbreviated offer for a voice-only question looks like this.

```json
{
  "session": {
    "type": "skydive",
    "computer": {
      "platform": "macos",
      "command_extensions": ["hangup"],
      "drawing": {"supported": ["ink", "annotations.clear"]},
      "reasoning_effort": "low",
      "timing": {
        "sleep_mode": "relative",
        "client_monotonic": true,
        "client_action_freshness": true
      }
    },
    "context": "You are controlling a Linux desktop. Answer questions with visible text1 ink."
  },
  "transport": {"type": "webrtc", "dcid": 0, "sdp": "<gathered offer>"}
}
```

The platform selects the command vocabulary. The context describes the actual display dimensions, desktop shortcuts, and available ink tools. A question spoken through the microphone needs no `session.input`. An initial text prompt adds a user message with an `input_text` content item. The successful response contains `transport.sdp`. Wait for `session.created` before submitting further instructions.

`--context` extends `session.context` independently of the initial user message. On Hyprland, the client automatically adds described Super shortcuts from the running Hyprland instance to that same field (disable with `--no-hyprland-bindings` or `"hyprland_bindings": false` in `session.json`). In a live test, a request to toggle a scratchpad elicited `hold cmd`, `hold option`, `press t`, `release` for the advertised Super+Alt+T binding.

The 16 KiB budget applies only to the shortcut list and is set by Freefall. In one live session, Skydive used randomly assigned shortcuts from the beginning, middle and end of 16,454 bytes of additional context. The service's maximum context size and the priority of these instructions are unknown.

## Media and command channel

| Stream | Client behavior |
| --- | --- |
| Video | Send-only H.264 at 90 kHz, packetization mode 1. The native worker encodes with OpenH264. Chrome uses a canvas stream. |
| Audio | Send/receive Opus negotiated as `opus/48000/2`. The Rust source sends 20 ms frames from mono PCM, an input WAV or silence. |
| Commands | A pre-negotiated ordered SCTP channel with ID 0 and an empty label, matching `transport.dcid`. Messages are UTF-8 JSON. |

A remote audio track and `sendrecv` SDP do not establish that speech was sent. The live voice tests received ink responses with zero incoming audio packets. A local loopback test independently verifies decoding and playback. `--speak-labels` is optional local synthesis.

With webrtc-rs 0.17.4 the service can deliver `session.created` before the worker has opened its pre-negotiated channel. The SCTP receive loop then creates the stream as an inbound channel and local open fails with a duplicate stream error. Both [`scripts/prepare-deps.sh`](../scripts/prepare-deps.sh) and the Nix flake prepare `.deps/webrtc-sctp` with [a small client-specific patch](../reserve-stream-zero.patch) that reserves stream zero before the reader starts and hands it to the first local open. This depends on freefall always negotiating that stream out of band. The regression test sends a message and waits for its SCTP acknowledgment before opening the local data channel.

## Input and visual replies

Every outbound event carries a unique `event_id` and a `type`. A mid-session typed request uses `input.text.append` with `text`, `source: "typed"` and a `submission_id`. The `input.accepted` event references the original event ID in `client_event_id`. It acknowledges submission only.

When the client advertises drawing, `session.created` has returned `style_profile: "ink"`. The controller names the available tools in the session context. A response can arrive in several separate commands.

```json
[
  {"type":"computer.ink","tool":"text1","points":["450,190"],"color":"blue","size":32,"text":"Saturn"},
  {"type":"computer.ink","tool":"pen","points":["684,475","991,475","991,602","684,602","684,475"],"color":"cyan","size":6},
  {"type":"computer.ink","tool":"eraser","points":["680,450","806,450"],"size":50}
]
```

`computer.text` types into the focused app. `computer.ink` with `tool: "text1"` draws a label at an image-pixel position. The renderer uses Pango for shaping and wrapping and Cairo for a transparent surface. The Wayland window is click-through. The sandbox composites the same ink onto the next frame. Eraser strokes clear pixels in that layer and remove any label they touch. `annotations.clear`, the terminal's `/clear` and the browser's **Clear Overlay** remove all ink. On a real desktop `text1` goes to one panel at the top center, whatever its position. Short text within 90 pixels of a stroke from the last 10 seconds stays in place as a label. Each reply or drawing disappears after 5 to 20 seconds, depending on text length. The sandbox keeps its ink. Disconnect also clears the status and releases held input.

## Command delivery

`computer.commands` carries `batch_seq` and `updates`. Only execute updates whose `op` is `ready`. A `begin` or `delta` can arrive in a separate batch. The controller tracks command IDs per connection to avoid repeating actions. Return one result for each completed command, preserving the IDs and order. Timestamps are integer microseconds since the client's monotonic start.

```json
{
  "event_id": "evt_example",
  "type": "computer.command.results",
  "results": [
    {"command_id":"cmd_a","status":"succeeded","timestamp":2060000},
    {"command_id":"cmd_b","status":"failed","code":"execution_failed","timestamp":2060320}
  ],
  "held_modifiers": []
}
```

freefall logs failure details locally. The service rejected unsupported result fields in testing. The command loop waits for a fresh frame before allowing input and exits on repeated capture failure.

- `computer.move` uses absolute or relative image coordinates. `computer.drag` can start a held button followed by moves and a release. Negative vertical scroll moves down in the tested apps.
- On Android, a drag can span several command batches. freefall stores its starting point, tracks moves locally and submits a single ADB swipe on release. A scroll command also becomes a swipe. A stale frame or disconnect discards unfinished gestures.
- `computer.hold`, `computer.press`, `computer.text` and `computer.release` handle keyboard actions. The Linux backend maps the `spotlight` hotkey to a launcher and the `cmd` modifier to Super, and the context reserves Ctrl for app shortcuts.
- `computer.safety.started`, `computer.safety.finished` and `computer.label.updated` supply status information. `computer.hangup` is acknowledged before disconnecting.
- `--trace` records the start, negotiated directions, channel events, command results, audio statistics and shutdown. It can contain private text. Keep traces outside the checkout.

## Saved instructions

The service has shown no memory between sessions. Freefall reads `instructions.md` before each desktop offer and places its text in `session.context`. The context also describes `@ff remember <text>` and `@ff forget <text>`. Freefall captures these `computer.text` commands locally, whether or not an overlay is available, and acknowledges them like any other command.

## Local actions

With a desktop overlay and [configured actions](../examples/hyprland.json), the client lists the available `@ff` phrases and descriptions in `session.context`. The wire protocol stays the same. For example, Skydive can send `{"type":"computer.text","text":"@ff roll"}`. Freefall looks up the exact name locally and runs the configured argument vector directly. Unknown names and extra arguments fail without typing into the focused app. The usual frame freshness, ready-state and command ID checks apply.

The acknowledgment carries the usual success or failure status. Freefall renders a short result in a replaceable overlay label. Skydive sees it in subsequent video frames. In a live test the model read a freshly generated six-digit ticket from the label and wrote the correct number with `text1`. No additional user message or tool extension was needed.
