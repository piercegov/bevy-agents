---
name: bevy-agent
description: Inspect, drive and verify a running Bevy game with the `bevy-agent` CLI (Bevy Remote Protocol), and write frame-stepped integration tests with `bevy_agent_harness::testing::TestApp`. Use when working on a Bevy game and you need to check that a change actually works, look at entities/components/resources, inject input, take screenshots, read game logs, or add tests for gameplay.
---

# bevy-agent: verify Bevy changes like a web developer would

You have two tools for checking your work on a Bevy game, and you should use them instead of
assuming a change works because it compiles:

1. **`bevy-agent`** talks to a *running* game over HTTP. Inspect entities, inject input, take
   screenshots, read logs, pause and step frames.
2. **`TestApp`** (in `bevy_agent_harness::testing`) runs the game *inside a test*, frame by
   frame, with input injection, component assertions and golden screenshots.

## Prerequisites (check once per session)

```sh
bevy-agent --version || cargo install --path <path-to>/bevy_agent/crates/bevy_agent_harness
grep -rn "AgentHarnessPlugin" src/ || echo "plugin missing"
```

If the plugin is missing, add it to the game's `App` (gate it however the project gates dev tools):

```rust
use bevy::log::LogPlugin;
use bevy_agent_harness::AgentHarnessPlugin;

App::new()
    // `agent_plugins` lets `bevy-agent run --headless` start the game without a window;
    // without that flag it changes nothing.
    .add_plugins(bevy_agent_harness::agent_plugins(DefaultPlugins.set(LogPlugin {
        custom_layer: bevy_agent_harness::log_layer, // makes `bevy-agent logs` work
        ..default()
    })))
    .add_plugins(AgentHarnessPlugin::default())      // BRP on http://127.0.0.1:15702
```

Without the `custom_layer` line `bevy-agent logs` fails with an explanation (it does not
print an empty list), and `status` shows `logs NOT captured`. Read the game's output file instead.

Components and resources you want to see must be reflectable: `#[derive(Reflect)]`,
`#[reflect(Component)]` (or `Resource`), and `app.register_type::<T>()`. If `bevy-agent get`
shows `"$error"`, inspect `$code`/`$status` and the message: a missing component is
separate from an unknown type or unreadable nested value. Registration alone cannot
serialize opaque third-party data; expose a small reflectable debug summary when needed.
Nested values/handles may need serialization support. `ls --with Foo` also needs type registration.

Events and messages you want to trigger, write or observe need `#[derive(Reflect)]` with
`#[reflect(Event)]` / `#[reflect(Message)]`. `bevy-agent event ls` and `message ls` show what
the running game exposes.

## Choose the smallest useful verification

Use ordinary `App`/`MinimalPlugins` tests for small rules. Use TestApp for scheduling,
input, physics and integration. A full game launch is needed for live/rendering changes,
not trivial rules or documentation changes.

## The verification loop

```sh
# 1. build, launch in the background and wait until the game answers
bevy-agent run --headless --size 1280x720 -- cargo run
# 2. orient yourself
bevy-agent status
bevy-agent diagnostics --json
bevy-agent ls --short
# 3. drive the game and observe
bevy-agent key space
bevy-agent get @Player --short
bevy-agent screenshot -o /tmp/shot.png     # then view the PNG
bevy-agent logs --level warn
# 4. always stop the game when done
bevy-agent stop
```

`run` returns once the game answers and prints its pid and the file holding its stdout/stderr.
It exits 1 with the last lines of that output if the command fails or the game dies during
startup (compile error, panic), so never loop on `status` to wait. It refuses to start while
another game answers on the same URL; after changing code use
`bevy-agent run --restart ... -- cargo run`. If a later command says `could not reach`, the game
has exited: read the output file named in the hint.

That output file is kept under 32 MiB (`run --log-max 8M` or `BEVY_AGENT_LOG_MAX` to change), so
a game that floods its log cannot fill the disk. A line repeated back to back is written once,
followed by `--- bevy-agent: last line repeated N more times ---`. Past the limit the middle is
dropped: the file keeps the start of the run and the newest output, with a
`--- bevy-agent: N lines (...) dropped here ...` line between them. Read the end of the file
(`tail`) for what happened last.

**Stale builds.** If you rebuild while the game is running, every command prints
`warning: the game binary was rebuilt after this process started ...` and `status` shows `STALE`.
Nothing you observe then reflects your change; restart with `run --restart` first.

**Headless or windowed.** Prefer `--headless`: no window opens, the size is exactly what you
ask for (so click coordinates and screenshots are reproducible), and no real mouse, keyboard
or focus change can interfere. It needs `agent_plugins(...)` in the game (see above; `run
--headless` fails and says so if it is missing). Without `--headless` the game opens a normal
window on the user's desktop: its size is up to the window manager, and the user's real mouse
and keyboard reach it too, so re-check `status` for the window size before clicking.

Every input command (`key`, `click`, `mouse ...`) blocks until the game has processed the
input, so the very next `get` already reflects it. For deterministic checks of time-based logic,
pause and step instead of sleeping:

```sh
bevy-agent pause
bevy-agent key --down d          # hold
bevy-agent step 60               # exactly 60 frames of 1/60 s
bevy-agent key --up d
bevy-agent get @Player Transform --short
bevy-agent resume
```

Commands exit non-zero when the thing you asked about is not there, so `&&` chains and `if`
work as checks:

```sh
bevy-agent get @Player Stunned && echo "player is stunned"   # exit 1: Stunned is not present
```

`get <entity> <Component>...` prints whatever it could read and then exits 1 with
`error: ... Stunned is not present` on stderr if any *named* component is missing or
unreadable. A bare `get @Player` (no component names) exits 0 and reports unreadable
components inline as `"$error"`. `event read --expect` exits 1 when nothing was recorded.

To check that an event fired, start recording *before* the action, then read:

```sh
bevy-agent event read PlayerDamaged            # first read starts recording
bevy-agent key space
bevy-agent event read PlayerDamaged --expect   # prints the events; exit 1 if there were none
```

## Worktrees, game readiness and matched screenshots

When other checkouts may be running, use `bevy-agent run --headless --isolated -- cargo run`.
The built-in harness HTTP server gets a free loopback port. Later commands in the same
Git checkout (including subdirectories) discover that launch. Outside Git, stay under the
launch directory. Use the same user and temp directory. Unset `BEVY_AGENT_URL` and omit
`--url` for discovery. Explicit URLs always select that endpoint directly.

`run --restart` keeps isolation. After `stop` or a crash, discovery refuses to switch to
another game, even if the port has been reused. Launch again with `--isolated`, or use
a plain `run` after stopping to return to the default. Reinstall the CLI and rebuild the game
with the updated harness for isolation and grouped edits. Refresh installed copies with
`bevy-agent skill install --for all --force`.

An answering server can still be loading. Inspect `resource get Loading` and wait for a
persistent game signal before editing or capturing. Use your game's reflected names.

```sh
bevy-agent wait --until Loading.done=true --timeout 90
bevy-agent wait --until 'Level.name="Inn"' --json
bevy-agent wait --until 'Jobs.items[0].progress>=0.9'
bevy-agent batch 'resource mutate CameraOrbit pitch -0.2' 'mutate @Player Transform translation.x -90'
bevy-agent scenario run tools/scenarios/house-interior.json --json
```

Conditions sample the JSON shape from `resource get`. Use typed JSON values with `=`, `==`,
`!=` or numeric `<`, `<=`, `>`, `>=`. Scalars work too (`Score=0`). A timeout exits nonzero
and includes the last observation if available. `--json` includes `matched` and `last`.
A paused clock can prevent progress, so wait before pausing or step deliberately.

Scenario files are JSON arrays of CLI command strings. For example, save the following
with names and values appropriate for the game.

```json
[
  "wait --until Loading.done=true --timeout 90",
  "pause",
  "resource mutate Clock hour 12",
  "resource mutate CameraOrbit pitch -0.2",
  "resource mutate CameraOrbit focus '[-90, 5.5, -226]'",
  "mutate @Player Transform translation '[-90, 0, -226]'",
  "step 1",
  "screenshot -o day.png",
  "resource mutate Clock hour 21",
  "step 1",
  "screenshot -o night.png",
  "resume"
]
```

`batch` accepts quoted commands or stdin (one command per line or the same JSON array).
Use shell-style quoting inside a step. No shell runs. Adjacent `mutate`, `insert`,
`resource mutate` and `resource set` writes share one request and one frame. Separate
groups with `wait`, `pause`, `step`, `resume`, `speed`, `key`, `click`, `mouse` or `screenshot`.
The CLI waits for each operation, then stops on the first error with the step number
and command. Earlier changes remain applied. Release held input or resume as needed.
Inspect each PNG after the run. Paths are relative to the CLI working directory.

## Edit and rerun live scripts

With a current harness and CLI, run `bevy-agent script run FILE --json` or
pipe a script to `bevy-agent script run -`. Edit the file and rerun against
the same session. Use the actual game's types. This example fits the demo.

```sh
bevy-agent script run - --var frames=120 --json <<'BA'
wait until Loading.done == true within 900
pause
checkpoint demo @Player.Transform, @Player.Health, Score
let coin = nearest(Coin, @Player)
set @Player.Transform.translation = $coin.Transform.translation + [0, -60, 0]
let before = @Player.Health
queue space
step $frames
assert @Player.Health < $before
screenshot "target/shots/hit.png"
reset demo
resume
BA
```

Use `let` for snapshots, `param frames = 60` for defaults, `named("Coin 1")`
for spaces, `all(Coin, Transform)` for IDs and `nearest(Coin, [x,y,z])`
for local Transform proximity. Use `for id in all(Coin)`, `if` / `else`
and `setup place(target, offset)` blocks closed by `end`. Use
`include "setup.ba"` relative to the calling file and
`call place($coin, [0,-60,0])`. Discover game commands with
`bevy-agent script commands` and call one with `do heal 10`.

The game executes adjacent instructions in the same update. A blocking
`key space` waits for delivery. Use `queue space` immediately before `step`
to land on its first frame. For a precise clip, pause and use
`record start "clip.mp4" high`, queue input, step, then `record stop`.
`step until Score > 0 within 120` advances one step per retry.
`wait until` samples without advancing virtual time itself. Use the outer
`--timeout` for the whole run. Inspect saved PNGs.

Failed assertions exit nonzero with source, operator, expected and actual
values. Earlier edits remain. Checkpoints persist across runs in this process
and restore only the named whole reflected values on surviving entities.
Use a game-supplied reset for entity lifetimes, physics or other hidden state.
See `crates/bevy_agent_harness/examples/scripts/README.md` in the harness repo.

## Diagnose a slow or failed capture

Run `bevy-agent diagnostics --json` twice. Compare `frame`, `render.completed`
and `render.age_ms`. The wall interval includes frame pacing. Main and render
schedule times are measured on the CPU and may overlap. `simulation_ms` and
the Bevy clock FPS in status can reflect manual steps. A missing render app
or unavailable timing (including GPU execution) is null.

- Check `render.pipelines` for queued, compiling, waiting-for-shader and failed
  counts and example labels. Inspect the error before retrying a failed shader.
  Even zero pending pipelines cannot establish game readiness. A screenshot
  can succeed while showing only the background. Check `pipelines_pending_at_request`
  in its JSON and wait on the game's loading signal before capturing again.
- For an old `screenshots.in_flight` ID, check the target and whether Bevy has
  started capture (`awaiting_readback`). For video compare `pending_readbacks`
  with `frames_written`. If readbacks finished, check ffmpeg and output storage.
- On timeout keep the condition's last observation, step and diagnostic hint.
  `diagnostics_fresh: false` means BRP could not provide a fresh sample within
  250 ms. Inspect the run log for a stalled frame, server overload or crash.

Finish with `bevy-agent stop --json`. Check the exit status and `outcome`.
Only `clean` and `already_stopped` succeed. The harness keeps driving pending
captures, encoding and pipeline work, then waits on the last GPU submission.
Inspect `drain`, `code`, `signal` and the run log on failure. A timeout can be
checked again. Do not use a repeated stop to dismiss an earlier crash. Launch
the actual game binary or an exec wrapper for verifiable exit status. A separate
wrapper returning zero, an unmanaged endpoint or a missing wait status can give
`unknown`. Rebuild both the CLI and game to get the full report.

## Recording a demo video

When the user wants to see a change in action (or asks for a demo), record a short clip and
give them the link (or the file path). Needs `ffmpeg` on the machine running the game.

```sh
bevy-agent pause
bevy-agent record start -o /tmp/dash-demo.mp4   # .mp4, .mov, .mkv, .webm or .gif
bevy-agent key --down d
bevy-agent step 60                # one second of video
bevy-agent key --up d
bevy-agent key space
bevy-agent step 90
bevy-agent record stop --share    # prints the saved file and a `watch http://...` link
bevy-agent resume
```

For higher quality use `record start --quality high -o clip.mp4`. H.264 uses
slow / CRF 17 instead of the default veryfast / CRF 20. Both use yuv420p.
MP4, MOV, M4V and MKV support high. WebM and GIF require normal. A custom
`BEVY_AGENT_FFMPEG` executable still works. Batch and scenario steps accept
`record start` and `record stop`. Run `share` separately after the scenario.

The video follows *game* time, one video frame per 1/60 s of it. While the game is paused
nothing is added, so the time you spend between commands never shows up, and `step N` adds
exactly N frames: script the demo with `pause` + `step` and it comes out smooth and
repeatable. Without `pause` it records in real time, including every gap between your
commands. Keep clips short (5 to 20 s) and show the feature being used, not just the result;
a recording stops by itself after `--max-seconds` (default 120) of game time. Use
`--fps 30` or a `.gif` name for something small enough to embed. `status` shows a running
recording; stopping the game attempts to finish the file and reports failures.

For mouse-driven features (camera pan, dragging objects, hover effects) use
`bevy-agent mouse drag X1 Y1 X2 Y2 --button right --frames 60` or
`mouse move X Y --frames 30`: the cursor travels smoothly, one step per frame, easing in and
out, with both cursor and relative-motion input like a real mouse. While the game is paused
these step it for exactly the frames they take, so they need no separate `step` and show up
in the recording. A plain `mouse move` or `click` jumps instantly, which looks wrong on video.
Add `--cursor` to `record start` for these demos: the video then shows a cursor arrow, a
highlight while a button is held and a ripple on every press, so the viewer can see what the
mouse did. It is drawn onto the video only, never into the game or its screenshots. Leave it
off when the game draws its own cursor or the mouse plays no part.

`--share` starts a small background web server for that one file and prints a link to a page
that plays it; pass the link on to the user. `bevy-agent share FILE` does the same for a video
or screenshot you already have. By default the link is a localhost address on the machine
running the command. That is enough when the user sits at that machine, or reaches it through
a terminal that forwards localhost links by itself (Rex does) or an `ssh -L` forward, so try it
first. Only if the user cannot open it, add `--bind tailscale` (this machine's Tailscale address)
or `--bind <ip>`; `BEVY_AGENT_SHARE_BIND` sets the default. Anyone who can reach
that address can see the file, so do not bind wider than the user asked for. The server exits
after 60 minutes without a request (`--idle-minutes`).

## Command cheatsheet

| Need | Command |
|---|---|
| Start / stop the game | `bevy-agent run --headless -- cargo run`, `run --restart -- cargo run`, `bevy-agent stop` |
| Multiple checkouts | `bevy-agent run --headless --isolated -- cargo run` |
| Game ready | `bevy-agent wait --until Loading.done=true --timeout 90` |
| Matched previews | `bevy-agent scenario run preview.json`, `bevy-agent batch < preview.json` |
| What is running | `bevy-agent status` (frame, window size, pid and binary, `STALE`, `headless`) |
| Pipeline, capture and timing health | `bevy-agent diagnostics`, `diagnostics --json` |
| Entity tree (names, components) | `bevy-agent ls --short`, `ls --with Enemy`, `ls --all` for internals |
| One entity | `bevy-agent get @Player`, `get 424v0 Transform Health`, `get @Player --all` for plumbing components |
| Query | `bevy-agent query --with Enemy -d Transform -d Health --short` |
| Change a field | `bevy-agent mutate @Player Transform translation.x 100` |
| Spawn / edit | `spawn '{"Coin":{},"Transform":{...}}'`, `insert`, `remove`, `despawn`, `reparent` |
| Resources | `bevy-agent resource ls`, `resource get Score`, `resource set`, `resource mutate` |
| Trigger an event | `bevy-agent event ls`, `event trigger Heal '{"amount": 5}'` (observers run immediately) |
| Did an event fire | `bevy-agent event read PlayerDamaged` before the action, `event read PlayerDamaged --expect` after; `event watch Foo -n 1` to stream |
| Write a message | `bevy-agent message ls`, `message write SpawnCoin '{"x": 0, "y": 50}'` (systems read it next frame) |
| Is my system scheduled | `bevy-agent schedule ls`, `schedule graph Update --grep my_game --short` |
| Type layout | `bevy-agent schema Health` |
| Keyboard | `bevy-agent key space`, `key w a s d`, `key --down w`, `key --up w`, `key --hold 10 space` |
| Mouse | `bevy-agent click 300 200`, `mouse move x y`, `mouse motion dx dy`, `mouse down|up`, `mouse scroll 1` |
| Drag / pan / smooth cursor | `bevy-agent mouse drag 900 250 400 450 --button right --frames 60`, `--via 300,150` to curve, `mouse move 400 300 --frames 30` to glide without a button |
| Screenshot | `bevy-agent screenshot -o /tmp/shot.png` (then look at it) |
| Demo video | `bevy-agent pause`, `record start -o /tmp/demo.mp4` (`--cursor` to show the mouse and clicks), inputs + `step N`, `record stop --share` |
| Link to a video or screenshot | `bevy-agent share /tmp/demo.mp4`, `share shot.png --bind tailscale` |
| Logs | `bevy-agent logs`, `logs --level error`, `logs --grep collision`, `logs --follow`, `logs --clear` |
| Time | `bevy-agent pause`, `resume`, `step 10`, `step 1 --dt 0.1`, `speed 0.25`, `wait 30` |
| Stream changes | `bevy-agent watch @Player Transform` |
| Anything else | `bevy-agent methods`, `bevy-agent call world.query '{...}'` |

Useful flags: `--json` when you will parse the output, `--short` for readable type names,
`--url http://127.0.0.1:15702` (or `BEVY_AGENT_URL`) if the port is not the default.

Entities can be written as `@Name`, as Bevy's `index v generation` form (`424v0`), or as the raw
u64 id. Key names accept `space`, `w`, `left`, `enter`, `esc`, `f5`, or Bevy's `KeyCode`
variants (`KeyW`, `ArrowLeft`). Click and cursor positions are logical window pixels with the
origin at the top-left, matching `Window::cursor_position()`.

## Writing tests with TestApp

Put gameplay tests in `tests/` and make the game logic addable as a plugin so tests can include it.

```rust
use bevy::prelude::*;
use bevy_agent_harness::testing::TestApp;

#[test]
fn jump_leaves_the_ground() {
    let mut app = TestApp::new();              // headless, fixed 1/60 s per frame
    app.add_plugins(my_game::GamePlugin);      // must be before the first advance
    app.advance(1);                            // runs Startup
    let player = app.single::<Player>();
    let y0 = app.component::<Transform>(player).translation.y;
    app.tap(KeyCode::Space);                   // press + release, 2 frames
    app.advance(5);
    app.assert_component::<Transform>(player, |t| t.translation.y > y0);
    app.assert_no_log_errors();
}
```

- Input helpers (`press`, `release`, `tap`, `hold(key, n)`, `move_cursor`, `click`, `scroll`)
  advance the app so the input is already processed when they return.
- Find things with `single::<C>()`, `entities_with::<C>()`, `find_by_name("Player")`.
- Read state with `get`, `component`, `resource`, `world()`; drive it with `run_until(max, |world| ...)`.
- Logs: `logs()`, `log_problems()`, `assert_no_log_errors()`. Each TestApp has its own
  buffer/filter; construction, `add_plugins`, `with_app`, advancement and screenshots
  enter serialized capture scopes that include synchronous Bevy workers. Raw app/world
  access is outside capture; use `with_app(|app| ...)` for captured configuration.
  Detached tasks need dedicated-process isolation. Do not nest capture-enabled TestApps
  inside capture scopes/systems. Existing subscribers and overflow fail log reads
  explicitly; `.capture_logs(false)` disables capture when unwanted.
- `entity_exists` checks ECS existence; `is_alive` is a compatibility alias, not a health check.
- For headless physics that reads `AssetEvent<Mesh>`, call
  `app.with_app(|app| { app.init_asset::<Mesh>(); });` before dependent plugins and before
  populating assets. Add other asset types only as required; a renderer is unnecessary.
- Visuals: `TestApp::with_rendering(640, 360)` then `screenshot()` or `assert_golden("name")`;
  `screenshot_with_timeout(Duration)` returns a Result with diagnostics on timeout.
  The default screenshot limit is 30 wall seconds, checked between updates.
  Inspect `app.diagnostics()` to compare wall timings with manual time.
  `start_recording("clip.mp4")` ... `stop_recording()` saves a video of the frames in between.
  UI is drawn and `click` reaches picking observers there, and `Hovered`/`Pressed` update; the
  deprecated `Interaction` does not react (same limit as headless runs). Golden PNGs live in `tests/golden/`; the first run creates them, `UPDATE_GOLDEN=1` rewrites
  them, and a failure writes `tests/golden/__failures__/<name>.actual.png` and `.diff.png` for
  you to look at. Rendering tests need a GPU (or lavapipe/SwiftShader).
- Components used in `TestApp` do **not** need `Reflect`; only the BRP path does.

Run with `cargo test`. If a test needs plugins that assume a window or audio device, disable them
in the game plugin under `cfg(test)` or accept the warnings in the log.

## Gotchas

- `bevy-agent` needs the game running; "could not reach" means it is not, or the port differs.
  Use `run --isolated` for multiple checkouts. Explicit `with_port(...)` and `--url` still work.
- Headless limits: the deprecated bevy_ui `Interaction` never reacts to the cursor in a headless
  run (Bevy only feeds it from window cameras), and `click` prints a note when the game uses it.
  Picking (`PointerClick` observers), `Hovered`/`Pressed` (its 0.20 replacements),
  `ButtonInput`, `Window::cursor_position()` and UI rendering all work. Headless runs at a steady
  60 updates per second and needs a GPU or software Vulkan. To check `Interaction`-driven
  buttons, use a windowed `run`.
- `screenshot -o` and `record start -o` paths are resolved by the CLI to absolute paths, but the
  *game process* writes the file, so it must be able to reach that path.
- `pause` freezes `Time<Virtual>`; systems still run every frame, so anything not driven by
  `Time` (or `FixedUpdate`) keeps going. Use `step` for controlled progress.
- `ls` hides Bevy-internal entities and plumbing components, and a bare `get @Player` leaves
  out plumbing components (`GlobalTransform`, `Aabb`, visibility and render bookkeeping) and
  says how many it hid. Name the component (`get @Hat GlobalTransform`) or pass `--all`
  (alias `--verbose`) to see them.
- Human-readable output keeps vectors on one line and is still valid JSON, but use `--json` when
  parsing: it is never filtered.
- `mutate` paths follow `bevy_reflect` syntax: `translation.x`, `.0` for tuple structs, `[2]` for
  lists. The error message tells you what the reflect type actually is.
- Negative numbers are plain values: `resource mutate CameraOrbit pitch -0.2`,
  `mouse motion -40 0`, `mouse scroll -1`. No `--` is needed.
- BRP serializes with reflection, so `spawn`/`insert` values must match the reflected shape
  (`Transform` needs `translation`, `rotation`, `scale`). Use `schema <Type>` to see it.
- Event and message values use the reflected shape, like `spawn` (`schema <Type>` shows it; omit
  the value for types without fields). An entity event names its target inside the value as a
  u64 id: `event trigger Explode '{"entity": 4294966870}'`; `@Name` does not work inside JSON.
- `event read` and `event watch` only see observer events (`commands.trigger`, `world.trigger`).
  Buffered messages (`MessageWriter`) can be written with `message write` but not read back;
  check their effect on components, resources or logs instead.
- `event read Foo` and `event read Foo --entity @X` are separate recordings, each starting at its
  own first read. A recording keeps the latest 1024 events and a game holds at most 64 recordings.
- `schedule graph` lists systems with their sets and explicit `before`/`after` constraints, not
  the order they run in. Schedules marked as running in `schedule ls` (`Main`) cannot be inspected.
- `bevy-agent stop` when you are done. A game left running holds the port and the GPU, and is
  the build the next session will silently talk to.

See `reference.md` next to this file for the raw `harness.*` JSON-RPC shapes when using `call`
or writing your own client.
