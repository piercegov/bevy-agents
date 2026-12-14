# harness.* method reference

All methods are JSON-RPC 2.0 over HTTP POST to the BRP endpoint (default
`http://127.0.0.1:15702`). Methods whose name contains `+watch` stream responses as
server-sent events (`data: {...}\n\n`) until the client disconnects.

Entities are u64 ids (`Entity::to_bits`). Component and resource names are fully qualified
type paths (`bevy_transform::components::transform::Transform`); the CLI resolves short names,
the raw protocol does not.

| method | params | result |
|---|---|---|
| `harness.status` | none | `{ frame, fps, elapsed, real_elapsed, delta, paused, speed, stepping, entities, windows: [{entity, primary, width, height, physical_width, physical_height, scale_factor, cursor, focused}], cameras: [{entity, name, active, order, target, size}], process: {pid, exe, uptime, stale, launch_id}, headless, log_capture, recording, diagnostics }`. `stale` is true when the executable on disk is newer than the running process |
| `harness.diagnostics` | none | `{ frame, paused, wall, simulation_ms, render, screenshots, recording, shutting_down }` |
| `harness.entity_tree` | `{ components?: true }` | `[{ entity, name, parent, components? }]` for every entity in one frame (`ls` uses it; a batch of `world.list_components` costs a frame per entity) |
| `harness.batch` | `{ edits: [{ method, params }, ...] }` | `{ frame, applied }` for one frame of ordered edits. On error, `error.data` has zero-based `index` and `applied` |
| `harness.script.commands` | none | sorted game command names for `do` |
| `harness.script.run` | `{ lines: [{ file, line, command }], vars?: object, cwd: absolute_path, timeout: seconds }` | a report for immediate completion or `{ id }` |
| `harness.script.result+watch` | `{ id }` | the completed script report |
| `harness.exit` | none | `null` acknowledges a request. Readbacks, recording and pipelines drain across updates before the final render wait. Only the launch monitor can confirm process exit |
| `harness.input.key` | `{ key?: KeyCode, keys?: [KeyCode], state?: "tap"\|"press"\|"release", hold_frames?: 1, delay?: 0 }` | `{ queued, horizon_frames }` |
| `harness.input.mouse` | `{ button?: "Left", state?: "tap"\|"press"\|"release", position?: [x, y], hold_frames?, delay? }` | `{ queued, horizon_frames }` |
| `harness.input.cursor` | `{ position?: [x, y], delta?: [dx, dy], delay? }` | `{ queued, horizon_frames }` |
| `harness.input.scroll` | `{ x?: 0, y: 1, unit?: "line"\|"pixel", delay? }` | `{ queued, horizon_frames }` |
| `harness.input.drag` | `{ from?: [x, y], to: [x, y], via?: [[x, y], ...], frames?: 30, button?: "Left", ease?: "smooth"\|"linear" }`; `from` defaults to the cursor, no `button` only moves it | `{ queued, horizon_frames, stepped_frames? }` (steps the game itself when paused) |
| `harness.input` | `{ actions: [Action \| { delay, action: Action }] }` where `Action` is `{kind: "key", key, state: "Pressed"\|"Released"}`, `{kind: "mouse_button", button, state}`, `{kind: "cursor", position}`, `{kind: "motion", delta}`, `{kind: "scroll", x, y, unit}` | `{ queued, horizon_frames }` |
| `harness.types` | `{ kind: "event"\|"message" }` | `[type_path, ...]` usable with `world.trigger_event` / `world.write_message` |
| `harness.events` | `{ event: type_path, entity?: entity }` | `{ recording_started, events: [value, ...], dropped }`; the first call per `(event, entity)` starts recording, later calls return and remove what was recorded since |
| `harness.logs` | `{ since?: seq, level?: "error"\|"warn"\|"info"\|"debug"\|"trace", limit?: 200, contains?: str, target?: prefix }` | `{ entries: [{seq, t, level, target, message}], next, matched, dropped }` |
| `harness.logs.clear` | none | `null` |
| `harness.pause` | none | status |
| `harness.resume` | none | status |
| `harness.step` | `{ frames?: 1, dt?: 0.01667 }` | status plus `until_frame` |
| `harness.time` | `{ speed?: f64, paused?: bool }` | status |
| `harness.wait_frame+watch` | `{ until_frame: u32 }` | status, once `frame >= until_frame` |
| `harness.screenshot` | `{ path?: string, camera?: entity, window?: entity }` | `{ id }` |
| `harness.screenshot.result+watch` | `{ id }` | `{ path, width, height, pipelines_pending_at_request }` or the same with `png_base64` in place of `path` |
| `harness.record.start` | `{ path: string, fps?: 60, max_seconds?: 120, cursor?: false, quality?: "normal"\|"high", camera?: entity, window?: entity }` | `{ path, quality, fps, frames, seconds }` |
| `harness.record.stop` | – | progress of the recording it stopped, or null |
| `harness.record.result+watch` | – | `{ path, quality, width, height, fps, frames, seconds, bytes }` once the file is finished |

`harness.batch` accepts `world.mutate_components`, `world.insert_components`,
`world.mutate_resources` and `world.insert_resources` with the usual fully qualified
BRP params. It runs in one exclusive world access. An ordinary JSON-RPC batch can span
multiple frames. A failed edit stops the group and earlier edits remain applied.
The CLI groups adjacent edits and numbers scenario steps starting at **1**.
`wait --until` uses `world.list_resources` and samples `world.get_resources` in the CLI.

For scripts the CLI expands includes and skips blank lines and full-line
comments. Send one-based source locations. The game resolves short type names,
runs until an update is needed, and continues in `RemoteLast`. Watch the
returned ID and disconnect on the first result. Reading results never reruns a
script. The last eight asynchronous reports remain available. A report with
`ok: false` is a script failure even on a successful RPC. Check `error`, `file`,
`line`, `command` and any `op`, `actual`, `expected` and previous `outputs`.

The diagnostics snapshot is also in status. `wall` has `frame_ms`, `smoothed_ms`
and `main_ms`. `render` has `completed`, `age_ms`, CPU `schedule_ms`, `gpu_ms`
(null without a measurement) and `pipelines` with `total`, `pending`, `queued`,
`compiling`, `waiting_for_shader`, `failed`, `pending_examples` and `failures`.
`render` is null without a renderer. `screenshots` has `requested`, `pending`,
`failed`, `in_flight` (up to eight IDs with ages and stages) and `last`.
Recording diagnostics include `state`, `captures`, `pending_readbacks`,
`frames_written`, `finalizing_ms` and `error`. The high preset is for H.264 only.
`BEVY_AGENT_FFMPEG` selects the encoder executable.

Timing notes:

- Input handlers run after `Last`; queued actions are delivered at the start of the next frame
  (in `First`, before picking's input pass and `InputSystems`), both as the specific messages
  (`KeyboardInput`, `MouseButtonInput`, `CursorMoved`, ...) and as `WindowEvent`, so a `delay` of
  0 means "next frame". `horizon_frames` is how many
  frames until the last queued action fires; wait `horizon_frames + 1` frames to be sure the
  game has reacted.
- `until_frame` from `harness.step` accounts for the frame in flight; pass it straight to
  `harness.wait_frame+watch`.
- Screenshots complete one or two frames after the request; the `+watch` call returns exactly one
  event and then closes.

Built-in BRP methods (from Bevy): `world.query`, `world.get_components`, `world.list_components`,
`world.spawn_entity`, `world.despawn_entity`, `world.insert_components`,
`world.remove_components`, `world.mutate_components`, `world.reparent_entities`,
`world.get_resources`, `world.list_resources`, `world.insert_resources`,
`world.remove_resources`, `world.mutate_resources`, `registry.schema`, `rpc.discover`, plus
`world.get_components+watch` and `world.list_components+watch`.

Events, messages and schedules:

| method | params | result |
|---|---|---|
| `world.trigger_event` | `{ event: type_path, value?: reflected value }` | `null`; observers have run when it returns |
| `world.write_message` | `{ message: type_path, value?: reflected value }` | `null`; written after the current frame's systems, read next frame |
| `world.observe+watch` | `{ event: type_path, entity?: entity }` | stream of `[value, ...]` batches; `{"$error", "$dropped"}` entries mark overflow or unserializable events. Shares its recording with `harness.events` |
| `schedule.list` | none | `{ schedule_labels, empty_schedule_labels, unavailable_schedule_labels }` |
| `schedule.graph` | `{ schedule_label: "Update" }` | `{ schedule_data: { name, systems: [{name, exclusive, ...}], system_sets, hierarchy: [[set, node]], dependency: [[first, second]], components, conflicts } }` where a node is `{"System": i}` or `{"SystemSet": i}` |

`harness.logs` returns an error instead of an empty list when the game did not install
`bevy_agent_harness::log_layer`.

Environment read by the game: `BEVY_AGENT_HEADLESS=1` (with `agent_plugins(...)`) runs without a
window; `BEVY_AGENT_SIZE=1280x720` sets the headless window and render size. `bevy-agent run
--headless --size` sets both.

`run --isolated` passes `BEVY_AGENT_SESSION=<port>:<launch UUID>` to the game.
The built-in transport binds loopback and assigns a separate ephemeral render port.
Discovered requests use `session.<launch UUID>.<method>` aliases so a different game on
the same port will reject them. Ordinary method names remain available for explicit
clients. This prevents accidental misrouting and provides no access control.

`bevy-agent methods` lists what the running game actually exposes.
