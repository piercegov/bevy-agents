# Live scripts

Build the CLI and a game using the updated harness once. The game needs
`AgentHarnessPlugin`, including when its dependency disables default features.
The CLI reads the script and its includes again on each run. Editing them
requires neither a Rust build nor a game restart.

From the workspace root, try the [check](check.ba) and [recording](clip.ba)
against the demo. Both use [the same setup](setup.ba). Skip the recording if
ffmpeg is unavailable.

```sh
cargo build --locked --bin bevy-agent --example demo
export PATH="$PWD/target/debug:$PATH"
bevy-agent run --headless --isolated --size 640x360 -- "$PWD/target/debug/examples/demo"
bevy-agent script commands
bevy-agent script run crates/bevy_agent_harness/examples/scripts/check.ba --json
bevy-agent script run crates/bevy_agent_harness/examples/scripts/clip.ba
bevy-agent script run crates/bevy_agent_harness/examples/scripts/clip.ba \
    --var frames=48 --var 'out="target/shots/short"'
bevy-agent stop --json
```

For an already running game, use the same checkout or set `--url`. Omit the
filename or pass `-` for stdin. Quote the shell heredoc delimiter to keep
`$variables` intact.

```sh
bevy-agent script run - --json <<'BA'
pause
checkpoint baseline @Player.Health
let hp = @Player.Health
queue space
step 2
assert @Player.Health < $hp
reset baseline
resume
BA
```

## Writing a setup

One instruction per line. Blank lines and `#` comments are fine. Strings are
double-quoted JSON. Includes are expanded locally relative to the including
file, or the CLI working directory for stdin. No shell runs. Use trusted scripts
and local dev endpoints. They can change game state, invoke registered commands
and overwrite capture files.

For a game that exposes these types and a `cast` command, a test could look like
this. Substitute your own reflected names and game command arguments.

```text
param gap = 10
param ability = "spark"
setup stage(target, distance)
    set TimeOfDay.hours = 12
    set CameraOrbit.pitch = -0.2
    set @Player.Transform.translation = $target.Transform.translation + [0, 0, $distance]
end

wait until Loading.done == true within 1800
pause
let dummy = nearest(TrainingDummy, @Player)
checkpoint staged TimeOfDay, CameraOrbit, @Player.Transform, $dummy.Health
call stage($dummy, $gap)
step 1
let before = $dummy.Health.hp
record start "target/shots/cast.mp4" high
do cast {"ability": $ability, "caster": @Player, "target": $dummy}
step 120
record stop
assert $dummy.Health.hp < $before
screenshot "target/shots/impact.png"
reset staged
resume
```

### Values and selectors

- `let name = expression` takes a snapshot. `$name` reads it. `param name = expression`
  sets a default only when the name is unbound. Repeat `--var name=JSON` for overrides.
  Entity variables hold exact numeric IDs. Reading `$enemy.Health.hp` samples the
  current value each time.
- `@Player` or `named("Coin 1")` requires a unique, exact Bevy Name.
  `all(Coin, Transform)` returns an array of IDs with every listed component,
  sorted by entity index. `len($coins)` counts it. `exists($id)` checks ECS
  existence, including generation. `exists(@Player)` is false for an absent name.
- `nearest(Coin, @Player)` excludes the origin entity and skips candidates
  without a finite local Transform translation. Ties favor the lowest entity
  index. Use `[x,y,z]` for a point or `[x,z]` for ground-plane distance.
  Parent transforms are ignored. An empty nearest selection fails.
- Use `Score`, `Clock.hour`, `$id.Health.hp`, `@Player.Transform.translation[0]`
  or `@Player.Transform.translation.x` to read registered data. Inspect the
  serialized shape with `resource get` and `get`. For a saved JSON object or
  list use `$result["hp"]` or `$items[0]`. Type names can be qualified with `::`.
- Expressions accept JSON scalars, arrays and objects containing expressions,
  parentheses, numeric `+ - * /`, pairwise vector `+ -`, string concatenation
  (`"shot-" + $i + ".png"`), and `== != < <= > >=`. Division produces a
  floating-point number. Ordering requires numbers. Use whole numbers for
  frame counts. Test floating-point movement with a range when appropriate.
- `set Clock.hour = 12` and `set @Player.Health.0 = 80` use BRP reflection paths
  on existing values. A newtype like the demo's Health reads as a scalar but
  writes its inner field with `.0`. Use `insert @Player.Targets = $dummy` or
  `insert Score = 0` to insert or replace a complete reflected value.
- `include "setup.ba"` expands in place. Define a top-level `setup name(a, b)`
  ending in `end`, then `call name(1, 2)`. Calls and individual loop iterations
  get local bindings and can read enclosing bindings. Use `if expression` with
  optional `else`, then `end`. Use `for item in all(Coin)` or `for i in range(3)`
  with `end`. The array is evaluated once. `range(3)` yields 0, 1, 2.

### Inputs, time and captures

The CLI sends the whole expanded program once after its usual session check.
The game runs consecutive operations together in `RemoteLast`, after the current
update. It continues there each frame as needed. One result stream suffices.
A late client cannot introduce extra frames between a step and its assertion.
Avoid other writers while a script is running.

| Command | Behavior |
|---|---|
| `pause`, `resume` | Control virtual time. Systems that ignore time still run. |
| `step 120` | Advance exactly 120 updates using the harness stepper, then stay paused. Its default delta is 1/60 s. Prior speed and step delta settings still apply. |
| `wait 2` | Wait for two updates without changing virtual time. |
| `wait until Loading.done == true within 900` | Sample now and after each of at most 900 updates. A missing named entity or registered value on the left can appear later. |
| `step until $enemy.Health.hp < $hp within 120` | Same check, advancing one fixed step per retry. Stops on the first matching update. |
| `key space`, `key --down d`, `key --up d`, `click [320,180]` | Wait through delivery, including the release of a tap. Click uses logical pixels and the left button. A key can be a string variable. |
| `queue space`, `queue --down d` | Queue for the next update and continue immediately. Put before `step` to trigger on its first frame. |
| `record start "out.mp4" high`, `record stop` | Optional `high` uses the existing H.264 preset. Stop waits for encoding. Use ffmpeg and pair these within one script. |
| `screenshot "out.png"` | Wait for the saved PNG. The game writes captures relative to the CLI's working directory. |
| `print expression`, `assert expression` | Report a value or require a true condition. |
| `do name expression` | Run a registered game command. Omitted arguments give JSON null. Read the result in `$result`. |

For a 120-frame clip at the default 60 Hz, pause, start recording, queue the
input, then step 120 without a blocking command in between. A paused update
before the first step can contribute an extra initial image. A screenshot
needs a render update, so keep virtual time paused until readback finishes.

### Checkpoints and failures

`checkpoint baseline Score, @Player.Transform, $target.Health` saves the named
**whole** reflected resources and components in this game process. A repeated
name overwrites the snapshot. `reset baseline` works in later invocations on
the same process. It checks that all original entities and values still exist,
then reinserts the saved values in order. Only use values that round-trip
through BRP. Inserts may trigger hooks and a write error can leave a partial
restore. Checkpoints do not restore entity lifetimes, other state, inputs,
random generators, queues, clocks or external saves. For an authoritative
reset, register a game command that uses the game's own save or reset logic.

Syntax, blocks, setup calls and game command names are checked before effects.
Runtime failures stop the script and exit nonzero. Earlier writes remain.
The runner requests release of keys it held and stops its own recording on
error. Already queued taps may still run. Check pause state before retrying.
Recover with a separate script such as `printf 'reset baseline\nresume\n' |
bevy-agent script run -` if the snapshot is still valid.

`--json` emits a single report. It includes `ok`, instruction and check counts,
start and end frame counters, and outputs with source, frame and value. A failed
comparison includes `file`, one-based `line`, `command`, `op`, `expected`,
`actual` and `matched`. A timeout keeps the last observation where available.
The default wall budget is 30 seconds for the run. Increase `--timeout` for
longer recordings. Limits are checked between commands or updates. Blocking
game callbacks cannot be interrupted. Disconnecting the client does not cancel
an accepted script.

One script runs at a time. Limits include 16 source levels, 1 MiB expanded
source, 10,000 instructions, 32 nested calls or loops, 1,024 outputs (4 MiB),
and 32 named checkpoints (4 MiB each). Use `batch` or `scenario run` for
existing CLI command lists and the full set of mouse and capture flags.

### Game commands

Use `bevy-agent script commands` to discover names. A plugin can register a
function taking `&mut World` and a JSON value, returning `anyhow::Result<Value>`.
Keep it short, validate arguments and return errors with context. Commands run
synchronously in the main world. Step afterward for normal systems to process
messages. For example, in a plugin's `build` method with a game-defined `Heal`
event, [the demo](../demo.rs) uses this pattern.

```rust
use bevy_agent_harness::ScriptAppExt;
app.register_script_command("heal", |world, args| {
    let amount: f32 = serde_json::from_value(args)?;
    anyhow::ensure!(amount.is_finite() && amount >= 0., "expected nonnegative healing");
    world.trigger(Heal { amount });
    Ok(serde_json::json!(amount))
});
```
