# bevy_agent

A Cargo workspace for tooling that makes Bevy games easier to develop with (and by) AI agents.

| crate | what it is |
|---|---|
| [`crates/bevy_agent_harness`](crates/bevy_agent_harness) | Plugin + CLI + test harness that lets an agent inspect, drive and verify a running Bevy game over the Bevy Remote Protocol. |

Requires Bevy 0.20.

## bevy_agent_harness

The goal is to bring Bevy development closer to web development: an agent changes some code,
launches the game, pokes at it, takes a screenshot, reads the logs, and checks that the change
actually did what it was supposed to, without a human in the loop.

It has three layers that work independently:

1. **`AgentHarnessPlugin`** (game side). Enables BRP over HTTP and adds `harness.*` methods for
   screenshots, input injection, log retrieval, pause/step, and status.
2. **`bevy-agent` CLI** and **`BrpClient`** (outside the game). Talk to a running game.
3. **`TestApp`** (in-process). Frame-stepped integration tests with input, assertions, captured
   logs, and golden screenshots rendered on a headless GPU.

### 1. Add the plugin to your game

```toml
[dependencies]
bevy_agent_harness = { path = "../bevy_agent/crates/bevy_agent_harness", default-features = false }
```

```rust
use bevy::prelude::*;
use bevy::log::LogPlugin;
use bevy_agent_harness::AgentHarnessPlugin;

App::new()
    // agent_plugins: lets `bevy-agent run --headless` start the game without a window
    .add_plugins(bevy_agent_harness::agent_plugins(DefaultPlugins.set(LogPlugin {
        custom_layer: bevy_agent_harness::log_layer,   // optional: enables `bevy-agent logs`
        ..default()
    })))
    .add_plugins(AgentHarnessPlugin::default())        // BRP on http://127.0.0.1:15702
    .run();
```

Components and resources you want to inspect must be reflectable and registered
(`#[derive(Reflect)] #[reflect(Component)]` + `app.register_type::<T>()`), which is the normal
BRP requirement. Gate the plugin behind a cargo feature or `cfg(debug_assertions)` for shipping builds.

### 2. Drive it from the shell

```sh
cargo install --path crates/bevy_agent_harness     # installs `bevy-agent`
cargo run -p bevy_agent_harness --example demo     # a small game to play with
```

```text
bevy-agent run -- cargo run             start the game in the background, wait until it answers
bevy-agent run --headless --size 1280x720 -- cargo run     no window, fixed size, no real input
bevy-agent run --restart -- cargo run   stop the running game first (do this after a rebuild)
bevy-agent stop                         stop the selected game
bevy-agent status                       frame, fps, time, pause state, windows, cameras, pid/binary
bevy-agent diagnostics --json           wall timings, pipelines, screenshots and video readbacks
bevy-agent ls --short                   entity tree with names and components
bevy-agent get @Player                  all components of the entity named "Player"
bevy-agent get 424v0 Transform Health   specific components (short names resolve automatically)
bevy-agent query --with Coin -d Transform
bevy-agent key space                    tap a key (waits until the game processed it)
bevy-agent key w --down / --up          hold / release
bevy-agent click 300 200                move cursor and click (logical pixels, top-left origin)
bevy-agent mouse move|motion|down|up|scroll
bevy-agent mouse drag 900 250 400 450 --button right --frames 60    smooth drag (camera pan, ...)
bevy-agent mouse move 400 300 --frames 30    glide the cursor instead of jumping
bevy-agent screenshot -o shot.png       captured by the game's renderer, saved as PNG
bevy-agent record start -o demo.mp4     record a video (needs ffmpeg); `record stop` finishes the file
bevy-agent record start --quality high  H.264 slow preset, CRF 17, yuv420p
bevy-agent record start --cursor        ...with a mouse cursor and click ripples drawn onto the video
bevy-agent record stop --share          ...and print a link that plays it in a browser
bevy-agent share demo.mp4               serve a video or screenshot on localhost (`--bind` to widen)
bevy-agent logs --level warn --follow   captured log output (needs the LogPlugin line above)
bevy-agent pause / resume / step 10     freeze Time<Virtual>; step advances 10 frames at fixed dt
bevy-agent wait 30                      block until 30 more frames have run
bevy-agent mutate @Player Transform translation.x -100     negative numbers need no `--`
bevy-agent spawn '{"Coin": {}, "Transform": {...}, "Name": "Extra"}'
bevy-agent insert|remove|despawn|reparent
bevy-agent resource get Score / set / mutate / ls
bevy-agent event ls / message ls        events and messages the game exposes (#[reflect(Event)] / #[reflect(Message)])
bevy-agent event trigger Heal '{"amount": 5}'
bevy-agent event read PlayerDamaged     events since the last read (first read starts recording); --expect exits 1 if none
bevy-agent event watch PlayerDamaged    stream events; -n 2 stops after two
bevy-agent message write SpawnCoin '{"x": 0, "y": 50}'
bevy-agent schedule ls / graph Update   schedules, and a schedule's systems with sets and ordering
bevy-agent schema Health                reflection schema of a type
bevy-agent watch @Player Transform      stream changes
bevy-agent call <method> '<json>'       any BRP method, raw
```

Global flags: `--url` (or `BEVY_AGENT_URL`), `--json` for machine-readable output, `--short` to
strip module paths from type names, `--timeout`. Entities can be written as the u64 BRP id, as
`index v generation` (what Bevy prints), or as `@Name`.

`run` fails with the tail of the game's output if the command exits or the game never answers,
and refuses to start while another game is answering on the same URL. The game's stdout and
stderr normally go to `bevy-agent-<port>.log` in the temp dir (`--log` to change), which is kept under
32 MiB (`run --log-max 8M` or `BEVY_AGENT_LOG_MAX` to change): a line repeated back to back is
written once with a count, and past the limit the middle of the log is dropped, so the file
always holds the start of the run and the newest output, with a line between them saying how much
is missing. Every command warns when
the game binary on disk is newer than the running process, so a forgotten restart cannot pass
for a verified change. `logs` fails with instructions (instead of printing nothing) when the
game did not install `log_layer`.

Headless runs need `agent_plugins(...)` around the game's plugin group. Cameras render to an
offscreen image that `screenshot` captures; UI is drawn and picking (`PointerClick`, `Hovered`, `Pressed`)
works, but the deprecated bevy_ui `Interaction` does not react to the cursor without a real window.

Exit codes are usable as checks: `get @Player Stunned` prints what it could read and exits 1
(with the reason on stderr) when a component you named is missing or unreadable, so
`bevy-agent get @Player Stunned && ...` only continues if it is there. A bare `get @Player`
exits 0 and reports unreadable components inline as `"$error"`.

`ls` hides Bevy-internal entities (observers, registered systems, resources-as-entities) and
plumbing components (`ViewVisibility`, `RenderEntity`, ...) unless you pass `--all`. A bare
`get @Player` hides the same plumbing components (and says how many); name one or pass `--all`
(alias `--verbose`) to see it. Output keeps vectors on one line; `--json` is strict, unfiltered JSON.

#### Isolate a checkout and wait for the game

Reinstall the CLI with `cargo install --path crates/bevy_agent_harness --force`, update the
game's harness dependency and rebuild the game for isolation and grouped edits. Conditional
waits use existing BRP resource methods. Refresh installed skills with
`bevy-agent skill install --for all --force` in the game checkout.

```sh
bevy-agent run --headless --isolated -- cargo run
bevy-agent wait --until Loading.done=true --timeout 90
bevy-agent status
bevy-agent stop
```

`--isolated` picks a free loopback port for the harness's built-in HTTP server, even with
`with_port(...)`. It also gives Bevy's render server its own ephemeral port. The CLI prints
the URL and per-run capped log path and includes both in `run --json`. Run subsequent commands
from anywhere under the same Git root (outside Git, under the launch directory). Discovery
uses the canonical path and private state in the user's temp directory. Use the same user
and temp directory across commands. Each discovered request targets a unique launch ID.
An exited game or a reused port leaves a stale session. Commands refuse to fall through to
another game, and repeated `stop` is safe. Isolated stop uses the scoped exit request and
never kills a PID from disk or the server.

`run --restart` preserves isolation. After stopping, use a plain `run` to return to the
default endpoint. `--url` and `BEVY_AGENT_URL` bypass discovery, so omit both when using
`--isolated`. Ordinary launches still honor the game's configured port. Custom transports
need explicit routing. Isolation prevents accidental cross-talk, and ordinary BRP clients
can still access the loopback endpoint.

`run` waits for BRP to answer. For game readiness, wait for a registered, serializable
resource field that stays set. Inspect `resource get Loading` for the JSON shape. Use a
unique short name or full type path, dotted fields and array indices. Scalar resources
work too. Comparisons accept JSON on the right, with `=`, `==`, `!=` and numeric
`<`, `<=`, `>`, `>=`. Quote the expression in the shell to preserve string quotes and operators.

```sh
bevy-agent wait --until 'Level.name="Inn"'
bevy-agent wait --until 'Jobs.items[0].progress>=0.9'
bevy-agent wait --until 'Score>=1' --timeout 10 --json
```

The CLI samples the resource until it matches or the wall-clock timeout expires (default
30 seconds). Missing registered resources can appear later. Unknown names, invalid fields
and reflection errors fail with a diagnostic. `--json` reports `matched`, `condition`,
`elapsed_ms` and the last observed value (`last`) when available. Failure exits nonzero.
Use `wait 30` for rendered frames and `step 30` for controlled game time.

#### Diagnose slow frames and captures

Run `bevy-agent diagnostics` or `bevy-agent diagnostics --json` twice to see progress.
`status --json` includes the same snapshot under `diagnostics`. Update the game harness
and CLI together. The following measurements are available without GPU profiling.

- `wall.frame_ms` is the interval between starts of main updates, including pacing.
  `wall.smoothed_ms` is its exponential moving average. `wall.main_ms` covers the
  harness probes in First through Last. `render.schedule_ms` measures the render
  schedule on the CPU. These scopes may overlap. Neither measures GPU execution.
  `simulation_ms` uses virtual time. The existing status `fps` is based on Bevy
  `Time<Real>`, which can be synthetic during stepping. Missing measurements and
  `gpu_ms` are null. An app without a RenderApp reports `render: null`.
- Compare `frame` with `render.completed` and `render.age_ms` (time since the last
  measured render update). Check `render.pipelines` for queued, compiling and
  waiting-for-shader counts, pending examples and terminal failures with labels and
  messages. A quiet pipeline cache cannot tell you whether the level has loaded.
- `screenshots.in_flight` lists IDs, age and stage for up to eight requests.
  `awaiting_readback` means Bevy marked the screenshot as capturing and the
  callback has yet to deliver the image. Check the camera target if that persists.
  A successful screenshot can still show only the background during startup.
  `pipelines_pending_at_request` reports the last available count when requested.
  Use a game readiness condition for the view you expect.
  `recording` shows pending readbacks, frames written to ffmpeg and finalization.
  With zero outstanding readbacks and a slow finalize, check the encoder and disk.

On timeout the CLI makes a diagnostic request with a separate 250 ms budget.
Check `diagnostics_fresh` before interpreting the snapshot. A stalled main thread
can also block BRP. In that case use the last sample and the output log from `run`.
Condition observations and failing scenario steps remain in the JSON error.

#### Verify shutdown

`bevy-agent stop --json` asks the harness to stop accepting captures and finish
pending screenshots and video, including a recording already finalizing. The app
keeps updating for up to 15 seconds while these and pipeline jobs drain. The last
render checks late pipeline work and waits for GPU submission completion with a
three-second budget. These limits are cooperative. They cannot preempt a blocked
driver call, game system or filesystem. The CLI has its own `--timeout` (30 seconds
by default). It never sends a signal to a PID supplied by a file or server.

A background parent started by `run` collects the OS status of the command.
For exact game status launch the binary directly or use a wrapper that calls
`exec`. The CLI reports the following `outcome` values.

| Outcome | Meaning |
|---|---|
| `clean` | The game process returned zero, with no reported shutdown error |
| `already_stopped` | No matching game or unreported launch remains |
| `crashed` / `forced` | Signal termination, including SIGSEGV or SIGABRT for a crash and SIGKILL or SIGTERM for forced termination |
| `failed` | The command returned a nonzero exit code |
| `incomplete` | The process returned zero but the requested drain failed or its expected report was missing |
| `unknown` | Exit could not be verified, for example on timeout, with an unmanaged server or when a separate wrapper returned zero |

Only the first two outcomes succeed. JSON includes `ok`, and when available the
command's `code`, `signal`, `status_source` (game or launcher), game and command
PIDs, log path and `drain` report. Compare `drain.pipelines_pending_at_exit` with
`drain.pipelines.pending` for work that settled during shutdown.
If the game already crashed, the next stop reports the failure once. A timeout
leaves the launch available for another check. A closed port alone proves no
exit status. The drain reduces outstanding work at teardown but cannot guarantee
driver safety.

#### Batch edits and replay captures

```sh
bevy-agent batch 'resource mutate CameraOrbit pitch -0.2' 'mutate @Player Transform translation.x -90'
bevy-agent batch <<'STEPS'
pause
resource mutate Clock hour 12
resource mutate CameraOrbit focus '[-90, 5.5, -226]'
mutate @Player Transform translation '[-90, 0, -226]'
step 1
screenshot -o interior.png
resume
STEPS
```

Save the same commands as a JSON array of strings for `scenario run FILE`. Try the
[demo scenario](examples/preview.json) from the workspace root. It captures the same view before
and after 36 frames of movement.

```sh
bevy-agent run --headless --isolated -- cargo run -p bevy_agent_harness --example demo
bevy-agent scenario run crates/bevy_agent_harness/examples/preview.json --json
bevy-agent stop
```

`batch` also reads a JSON array from stdin. Each string uses CLI arguments with shell-style
quoting, without shell execution or expansion. Relative screenshot paths start at the CLI's
working directory. After resolving names, adjacent `mutate`, `insert`, `resource mutate` and
`resource set` commands share one `harness.batch` request and one game frame. Other commands
run in order and separate edit groups. Supported commands are `wait`, `pause`, `resume`,
`step`, `speed`, `key`, `click`, `mouse`, `screenshot`, `record start` and `record stop`. Blocking steps inherit the outer
`--timeout` unless overridden on the step. Use `--json` on the invocation for one report.

An error stops execution and identifies the one-based step and command. Earlier edits
remain applied, including successful edits in the same group. A failure can leave time
paused or a key held. Release inputs and resume or restart before retrying.

#### Live scripts

Use [scripts](examples/scripts/README.md) for checks that depend on live
state. Rebuild the game and CLI once with the updated harness, then edit and
rerun scripts on the same game. Try the [demo check](examples/scripts/check.ba)
or the [recording](examples/scripts/clip.ba) with ffmpeg installed.

```sh
bevy-agent script run crates/bevy_agent_harness/examples/scripts/check.ba --json
bevy-agent script run crates/bevy_agent_harness/examples/scripts/clip.ba --var frames=120
bevy-agent script run - <<'BA'
pause
let before = @Player.Health
queue space
step 2
assert @Player.Health < $before
resume
BA
```

The CLI expands includes. The game executes queries, edits, control flow,
assertions and captures in order, with no client round trip per step.
`--json` reports source locations and expected and actual values on failed
checks. Checkpoints restore selected reflected values on existing entities.
Use `ScriptAppExt::register_script_command` for game-specific actions or a
full reset. Discover the available actions with `bevy-agent script commands`.

#### Record a high-quality clip

```sh
bevy-agent batch 'pause' 'record start --quality high -o walk.mp4' 'key --down d' 'step 60' 'key --up d' 'record stop' 'resume'
```

The same commands work in scenarios. Share the finished file separately. The normal
H.264 preset uses CRF 20 and veryfast. High uses CRF 17 and slow. Both use yuv420p,
pad odd dimensions and enable faststart for MP4, M4V and MOV. MKV also uses H.264.
WebM (VP9) and GIF retain their existing settings and reject high. Set
`BEVY_AGENT_FFMPEG` in the game's environment to select a custom executable.
`record stop` waits up to 120 seconds by default as a standalone command.
A missing frame or stalled encoder can fail the recording. Check the result
before relying on a file.

### 3. Write tests

```rust
use bevy::prelude::*;
use bevy_agent_harness::testing::TestApp;

#[test]
fn space_damages_the_player() {
    let mut app = TestApp::new();               // headless, no GPU, fixed 1/60 s per frame
    app.add_plugins(my_game::GamePlugin);
    app.advance(1);                             // runs Startup
    let player = app.single::<Player>();
    app.tap(KeyCode::Space);                    // press + release, advances two frames
    app.advance(10);
    app.assert_component::<Health>(player, |h| h.0 < 100.0);
    app.assert_no_log_errors();
}

#[test]
fn title_screen_looks_right() {
    let mut app = TestApp::with_rendering(640, 360);   // real wgpu renderer, offscreen
    app.add_plugins(my_game::GamePlugin);
    app.advance(3);
    app.assert_golden("title_screen");          // tests/golden/title_screen.png
}
```

`TestApp` API highlights:

- `advance(frames)`, `advance_secs(s)`, `run_until(max_frames, |world| ...)`
- `press` / `release` / `tap` / `hold(key, frames)` / `move_cursor` / `click` / `scroll`; each
  advances the app so the input has been processed when it returns. `queue()` gives raw control.
- `get::<C>(e)`, `component::<C>(e)`, `assert_component::<C>(e, pred)`, `single::<C>()`,
  `entities_with::<C>()`, `find_by_name("Player")`, `resource::<R>()`, `component_names(e)`
- `logs()`, `log_problems()`, `assert_no_log_errors()`
- `drag(from, to, frames)` and `drag_with(Drag::new(from, to).via(p).button(..).ease(..))`: a smooth
  cursor path, one step per frame, with the button held.
- `screenshot()`, `save_screenshot(path)`, `assert_golden(name)`, `assert_golden_with(name, GoldenOptions)`.
  Missing golden files are created on first run; `UPDATE_GOLDEN=1` rewrites them; failures write
  `tests/golden/__failures__/<name>.actual.png` and `.diff.png`.
- `diagnostics()` returns the frame and render snapshot. `screenshot_with_timeout(Duration)`
  returns a Result with progress on failure. The default `screenshot()` waits up to 30
  wall seconds, checked between updates, and panics on failure.
- `start_recording_with(RecordOptions::new(path).quality(Quality::High).cursor(true))`
  selects high quality and the mouse overlay. Import both types from
  `bevy_agent_harness::harness::record`.
- `start_recording(path)`, `stop_recording()`: a video of the frames advanced in between
  (rendering tests only, needs `ffmpeg`).

Use ordinary `App`/`MinimalPlugins` tests for small rules. Use TestApp for scheduling,
input, physics, and integration; launch the game only when live behavior or rendering
needs verification.

TestApp captures logs during construction, `add_plugins`, `with_app`, frame advancement,
and screenshots. Each app has its own buffer and target/level filter. Capture scopes
are serialized process-wide so synchronous Bevy worker logs reach the active app.
Detached/background work that outlives those scopes requires a dedicated process;
never run another capture-enabled TestApp from inside a capture scope or its systems.
Raw `app_mut()`/`world_mut()` operations are outside capture: use `with_app` when their
logs matter. An existing tracing subscriber or overflow makes log reads/assertions
fail explicitly. Use `TestApp::builder().capture_logs(false)` when capture is unwanted.
Filters accept `warn,my_game=debug`, not span/field directives.

For headless physics that reads mesh asset messages, initialize the asset type before
adding dependent plugins (no renderer required):

```rust,ignore
app.with_app(|app| {
    app.init_asset::<Mesh>();
    // Initialize StandardMaterial too only if your game systems require it.
    app.add_plugins(MyPhysicsPlugin);
});
```

Do this before populating assets; do not reinitialize an already configured asset type.
`entity_exists(entity)` checks ECS existence, including entities with a game's `Dead`
marker. `is_alive` remains a compatibility alias with the same meaning.

The harness replaces Bevy's `world.observe+watch` handler (unfixed as of 0.20.1) to return serialization
errors as data instead of panicking. It retains at most 1024 events per event/entity
key and 64 keys per world; overflow is reported as a `$dropped` error record. Successful
payloads retain Bevy's format. Keys persist for the world's lifetime, and readers of
the same key share a draining queue. This is live observation, not a durable event
recorder. Events need registered `ReflectEvent` metadata and serializable fields;
nonreflectable events need an application adapter.

Rendering tests need a wgpu adapter. On a headless CI box use lavapipe (`mesa-vulkan-drivers`)
or SwiftShader, or keep rendering tests behind a feature.

### 4. Teach your agent (bundled skill)

The crate ships a [skill](crates/bevy_agent_harness/skill/SKILL.md) describing the verification
workflow, the command cheatsheet, `TestApp` usage and the gotchas. Install it into a game repo:

```sh
cd my_game
bevy-agent skill install                 # Claude Code: .claude/skills/bevy-agent/
bevy-agent skill install --for codex     # Codex and other Agent Skills tools: .agents/skills/bevy-agent/
bevy-agent skill install --for all       # both
bevy-agent skill install --dir ~/.agents # user-wide (also ~/.claude)
bevy-agent skill print                   # dump SKILL.md, e.g. to paste into CLAUDE.md
```

Project installs also append a short pointer to `AGENTS.md` (created if needed, skipped with
`--no-agents-md`), so tools without skill support still find the instructions. The files are
plain copies embedded in the binary; rerun `skill install --force` after upgrading the crate to
refresh them. The skill triggers when the agent is working on a Bevy game and needs to verify a
change, inspect state, inject input, or write gameplay tests.

### How it works

- Input is injected by writing the same `KeyboardInput` / `MouseButtonInput` / `CursorMoved` /
  `MouseMotion` / `MouseWheel` messages winit would, at the start of the next frame, so
  `ButtonInput::just_pressed` and friends behave exactly as with a real keyboard.
- Pause freezes `Time<Virtual>`; systems still run (rendering, BRP, UI), but anything driven by
  `Time` or `FixedUpdate` stops. `step` temporarily switches to `TimeUpdateStrategy::ManualDuration`
  so each stepped frame advances by exactly `dt`, then restores the previous strategy.
- Screenshots use Bevy's own `Screenshot` component. Because capture is asynchronous, the BRP flow
  is `harness.screenshot` (returns an id) followed by `harness.screenshot.result+watch`, which
  streams one response when the image is ready. The CLI hides this.
- Video recording (`harness.record.start` / `.stop` / `.result+watch`) takes one `Screenshot` per
  `1 / fps` seconds of `Time<Virtual>` and pipes the raw frames to an `ffmpeg` child process
  (`BEVY_AGENT_FFMPEG` overrides the executable) on a background thread. Sampling by game time
  means a paused game adds nothing, stepped frames come out evenly spaced however slow capture
  is, and a slow real-time frame is repeated instead of speeding the video up. The file
  extension picks the format: mp4/mov/mkv (H.264), webm (VP9) or gif.
  With `cursor: true` each frame carries the cursor position (as a fraction of the window),
  whether a button is down and the presses still rippling; the encoder thread paints an arrow,
  a hold highlight and expanding rings onto the pixels, so the game world is never touched.
- `share` (and `record stop --share`) re-runs the CLI in the background as a small HTTP server
  for one file: a player page at `/` and the file itself with Range support, which browsers
  need for video. It binds to 127.0.0.1 unless told otherwise (`--bind <ip>` or
  `--bind tailscale`, or `BEVY_AGENT_SHARE_BIND`), has no authentication, and exits after
  `--idle-minutes` (default 60) without a request.
- Logs are captured by a `tracing` layer into a process-global ring buffer; `harness.logs`
  supports `since`, `level`, `contains`, `target`, `limit`.
- `TestApp::with_rendering` builds `DefaultPlugins` without winit and pipelined rendering, keeps a
  `Window` entity (so cursor/window queries work), and retargets any camera that renders to a
  window onto an offscreen texture.

### Workspace layout

```
bevy_agent/
  Cargo.toml                  workspace
  crates/bevy_agent_harness/  the crate
    src/harness/              AgentHarnessPlugin and harness.* BRP methods
    src/client.rs             BrpClient (feature `client`)
    src/testing.rs            TestApp, golden diffs
    src/bin/bevy-agent.rs     CLI (feature `cli`, default)
    examples/demo.rs          sample game
    tests/                    TestApp tests, headless render test
```

### Roadmap / ideas

- MCP server mode (`bevy-agent mcp`) wrapping the same client, for hosts that prefer tools over a CLI.
- `bevy-agent diff-screenshot` for golden comparisons against a live game.
- Gamepad injection, text input, and window resize.
- A `record` / `replay` of injected inputs to turn a manual session into a test.
