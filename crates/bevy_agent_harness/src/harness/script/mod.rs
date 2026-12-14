//! Small, bounded scenario programs. A run owns its continuation in the game,
//! so a slow client cannot add frames between a step and an observation.
mod eval;
mod syntax;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use bevy::diagnostic::FrameCount;
use bevy::ecs::system::RunSystemOnce;
use bevy::prelude::{App, In, IntoScheduleConfigs, Res, Resource, World};
use bevy::remote::{BrpResult, RemoteLast, RemoteSystems};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::eval::{Env, Slot, checked};
use self::syntax::{Instruction, Op};
use super::{input, invalid_params, record, screenshot, step};

/// A script line and its original location, including lines from other files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    pub file: String,
    pub line: usize,
    pub command: String,
}

impl std::fmt::Display for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{} (`{}`)", self.file, self.line, self.command)
    }
}

/// A game-supplied synchronous command. The argument and result are JSON values.
pub type Command = fn(&mut World, Value) -> Result<Value>;

#[derive(Resource, Default)]
struct Commands(HashMap<String, Command>);

/// Add game-specific operations to `do NAME expression`. Register from a game
/// plugin, before or after adding the harness. Handlers run with exclusive
/// world access and should validate arguments and return promptly.
pub trait ScriptAppExt {
    fn register_script_command(&mut self, name: &str, command: Command) -> &mut Self;
}

impl ScriptAppExt for App {
    fn register_script_command(&mut self, name: &str, command: Command) -> &mut Self {
        self.init_resource::<Commands>();
        let mut commands = self.world_mut().resource_mut::<Commands>();
        assert!(
            commands.0.insert(name.into(), command).is_none(),
            "duplicate script command {name}"
        );
        self
    }
}

#[derive(Resource, Default)]
struct Checkpoints(HashMap<String, Vec<(Slot, Value)>>);

#[derive(Resource, Default)]
struct Jobs {
    next: u64,
    active: Option<Run>,
    finished: VecDeque<(u64, Value)>,
}

pub(super) fn plugin(app: &mut App) {
    app.init_resource::<Jobs>()
        .init_resource::<Checkpoints>()
        .init_resource::<Commands>()
        .add_systems(
            RemoteLast,
            tick.before(RemoteSystems::ProcessRequests)
                .run_if(|jobs: Res<Jobs>| jobs.active.is_some()),
        );
}

#[derive(Deserialize)]
struct Request {
    lines: Vec<Line>,
    #[serde(default)]
    vars: HashMap<String, Value>,
    cwd: PathBuf,
    timeout: f64,
}

fn failure(error: anyhow::Error) -> Value {
    let mut report = error
        .downcast_ref::<Line>()
        .map_or_else(|| json!({}), |line| json!(line));
    report["error"] = json!(format!("{error:#}"));
    report["ok"] = json!(false);
    report
}

/// List the operations available to `do` in this game.
pub fn commands(In(_): In<Option<Value>>, world: &World) -> BrpResult {
    let mut names: Vec<_> = world.resource::<Commands>().0.keys().collect();
    names.sort();
    Ok(json!(names))
}

/// Start once. Pure reads, edits and assertions can finish in this request.
pub fn run(In(params): In<Option<Value>>, world: &mut World) -> BrpResult {
    let request: Request = serde_json::from_value(params.unwrap_or_default())
        .map_err(|e| invalid_params(e.to_string()))?;
    if world.resource::<Jobs>().active.is_some() {
        return Err(invalid_params("a script is already running"));
    }
    let mut run = match Run::new(world, request) {
        Ok(run) => run,
        Err(e) => return Ok(failure(e)),
    };
    if let Some(report) = run.advance(world) {
        return Ok(report);
    }
    let mut jobs = world.resource_mut::<Jobs>();
    jobs.next += 1;
    jobs.active = Some(run);
    Ok(json!({ "id": jobs.next }))
}

// Only tick jobs started in earlier frames. The result watcher is read-only:
// reconnects or multiple readers can never replay a mutation.
fn tick(world: &mut World) {
    let mut run = world.resource_mut::<Jobs>().active.take().unwrap();
    let report = run.advance(world);
    let mut jobs = world.resource_mut::<Jobs>();
    if let Some(report) = report {
        let id = jobs.next;
        jobs.finished.push_back((id, report));
        if jobs.finished.len() > 8 {
            jobs.finished.pop_front();
        }
    } else {
        jobs.active = Some(run);
    }
}

pub fn result(In(params): In<Option<Value>>, world: &mut World) -> BrpResult<Option<Value>> {
    let id = params
        .as_ref()
        .and_then(|p| p["id"].as_u64())
        .ok_or_else(|| invalid_params("expected script id"))?;
    let jobs = world.resource::<Jobs>();
    if jobs.active.is_some() && jobs.next == id {
        return Ok(None);
    }
    jobs.finished
        .iter()
        .find(|(n, _)| *n == id)
        .map(|(_, report)| Some(report.clone()))
        .ok_or_else(|| invalid_params("unknown or expired script id"))
}

enum Pending {
    Frames(u32),
    Until(u32),
    Screenshot(Value),
    Recording,
}

enum Block {
    Call(usize),
    Loop(std::vec::IntoIter<Value>),
}

struct Run {
    code: Vec<Instruction>,
    pc: usize,
    stack: Vec<Block>,
    env: Env,
    pending: Option<Pending>,
    cwd: PathBuf,
    start: Instant,
    timeout: Duration,
    start_frame: u32,
    steps: usize,
    checks: usize,
    outputs: Vec<Value>,
    output_bytes: usize,
    observation: Option<Value>,
    held: HashSet<String>,
    recording: bool,
    stepping: bool,
}

fn frames(value: Value) -> Result<u32> {
    value
        .as_u64()
        .filter(|n| (1..=1_000_000).contains(n))
        .map(|n| n as u32)
        .with_context(|| format!("expected 1..=1000000 frames, got {value}"))
}

impl Run {
    fn new(world: &World, request: Request) -> Result<Self> {
        let timeout = Duration::try_from_secs_f64(request.timeout)?;
        ensure!(!timeout.is_zero(), "script timeout must be positive");
        ensure!(
            request.lines.len() <= 10_000,
            "script exceeds 10000 source lines"
        );
        let code = syntax::compile(request.lines)?;
        for instruction in &code {
            if let Op::Do(name, _) = &instruction.op
                && !world.resource::<Commands>().0.contains_key(name)
            {
                return Err(
                    anyhow!("unknown game command `{name}`").context(instruction.line.clone())
                );
            }
        }
        Ok(Self {
            code,
            pc: 0,
            stack: vec![],
            env: Env::new(world, request.vars)?,
            pending: None,
            cwd: request.cwd,
            start: Instant::now(),
            timeout,
            start_frame: world.resource::<FrameCount>().0,
            steps: 0,
            checks: 0,
            outputs: vec![],
            output_bytes: 0,
            observation: None,
            held: HashSet::new(),
            recording: false,
            stepping: false,
        })
    }

    fn advance(&mut self, world: &mut World) -> Option<Value> {
        let mut report = match self.execute(world) {
            Ok(false) => return None,
            Ok(true) => json!({"ok":true}),
            Err(e) => {
                for key in self.held.drain() {
                    let _ = world.run_system_once_with(
                        input::inject_key,
                        Some(json!({"key":key, "state":"release"})),
                    );
                }
                if self.recording {
                    world.resource_mut::<record::Recorder>().stop();
                }
                if self.stepping {
                    world.resource_mut::<step::Stepper>().remaining = 0;
                }
                let mut report = failure(e.context(self.code[self.pc].line.clone()));
                if let Some(Value::Object(observation)) = self.observation.take() {
                    report.as_object_mut().unwrap().extend(observation);
                }
                report
            }
        };
        report["start_frame"] = json!(self.start_frame);
        report["frame"] = json!(world.resource::<FrameCount>().0);
        report["steps"] = json!(self.steps);
        report["checks"] = json!(self.checks);
        report["outputs"] = Value::Array(std::mem::take(&mut self.outputs));
        Some(report)
    }

    fn output(&mut self, world: &World, value: Value) -> Result<()> {
        ensure!(self.outputs.len() < 1024, "too many outputs");
        let mut entry = json!(self.code[self.pc].line);
        entry["frame"] = json!(world.resource::<FrameCount>().0);
        entry["value"] = value;
        self.output_bytes += serde_json::to_vec(&entry)?.len();
        ensure!(
            self.output_bytes <= 4 * 1024 * 1024,
            "script output exceeds 4 MiB"
        );
        self.outputs.push(entry);
        Ok(())
    }

    fn check(&mut self, world: &mut World, obs: Value, remaining: Option<u32>) -> Result<()> {
        if obs["matched"] == true {
            self.checks += 1;
            self.observation = None;
            self.output(world, obs)?;
        } else {
            self.observation = Some(obs);
            let obs = self.observation.as_ref().unwrap();
            if let Some(reason) = obs["comparison_error"].as_str() {
                bail!(
                    "{reason}: actual {}, expected {} {}",
                    obs["actual"],
                    obs["op"].as_str().unwrap(),
                    obs["expected"]
                );
            }
            let Some(n @ 1..) = remaining else {
                bail!(
                    "{}: expected {} {}, actual {}",
                    if remaining.is_some() {
                        "wait timed out"
                    } else {
                        "assertion failed"
                    },
                    obs["op"].as_str().unwrap(),
                    obs["expected"],
                    obs["missing"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| obs["actual"].to_string())
                );
            };
            if matches!(self.code[self.pc].op, Op::Until { step: true, .. }) {
                let mut stepper = world.resource_mut::<step::Stepper>();
                ensure!(stepper.remaining == 0, "already stepping");
                stepper.paused = true;
                stepper.step(1, None);
                self.stepping = true;
            }
            self.pending = Some(Pending::Until(n));
        }
        Ok(())
    }

    /// Resume at the *same* instruction until its effect has completed.
    fn poll(&mut self, world: &mut World, pending: Pending) -> Result<()> {
        match pending {
            Pending::Frames(n) => {
                if n > 1 {
                    self.pending = Some(Pending::Frames(n - 1));
                } else {
                    self.stepping = false;
                }
            }
            Pending::Until(n) => {
                self.stepping = false;
                let Op::Until { condition, .. } = &self.code[self.pc].op else {
                    unreachable!()
                };
                let obs = self.env.observe(world, condition, true)?;
                self.check(world, obs, Some(n - 1))?;
            }
            Pending::Screenshot(id) => {
                if let Some(shot) = checked(
                    world
                        .run_system_once_with(screenshot::poll_result, Some(id.clone()))
                        .map_err(|e| anyhow!("{e}"))?,
                )? {
                    self.output(world, shot)?;
                } else {
                    self.pending = Some(Pending::Screenshot(id));
                }
            }
            Pending::Recording => {
                if let Some(video) = checked(
                    world
                        .run_system_once_with(record::poll_result, None)
                        .map_err(|e| anyhow!("{e}"))?,
                )? {
                    self.recording = false;
                    self.output(world, video)?;
                } else {
                    self.pending = Some(Pending::Recording);
                }
            }
        }
        Ok(())
    }

    fn execute(&mut self, world: &mut World) -> Result<bool> {
        while self.pc < self.code.len() {
            ensure!(
                self.start.elapsed() < self.timeout,
                "script timed out after {:.3}s",
                self.timeout.as_secs_f64()
            );
            if let Some(pending) = self.pending.take() {
                self.poll(world, pending)?;
                if self.pending.is_some() {
                    return Ok(false);
                }
                self.pc += 1;
                continue;
            }
            self.steps += 1;
            ensure!(self.steps <= 10_000, "instruction limit exceeded");
            ensure!(self.stack.len() <= 32, "call/loop depth exceeded");
            let Instruction { op, jump, .. } = &self.code[self.pc];
            let mut next = self.pc + 1;
            let env = &mut self.env;
            match op {
                Op::Let(name, expr, default) => {
                    if !default || env.var(name).is_none() {
                        let value = env.eval(world, expr)?;
                        env.bind(name, value)?;
                    }
                }
                Op::Set(field, expr, insert) => {
                    let slot = env.slot(world, field)?;
                    let value = env.eval(world, expr)?;
                    slot.write(world, &field.path, value, *insert)?;
                }
                Op::Print(expr) => {
                    let value = env.eval(world, expr)?;
                    self.output(world, value)?;
                }
                Op::Assert(expr) => {
                    let obs = env.observe(world, expr, false)?;
                    self.check(world, obs, None)?;
                }
                Op::If(expr) => {
                    if !env
                        .eval(world, expr)?
                        .as_bool()
                        .context("if expects a boolean")?
                    {
                        next = *jump;
                    }
                }
                Op::Setup(..) | Op::Else => next = *jump,
                Op::Call(_, args) => {
                    let Op::Setup(_, params) = &self.code[*jump].op else {
                        unreachable!()
                    };
                    let scope = params
                        .iter()
                        .cloned()
                        .zip(args.iter())
                        .map(|(name, arg)| Ok((name, env.eval(world, arg)?)))
                        .collect::<Result<_>>()?;
                    env.scopes.push(scope);
                    self.stack.push(Block::Call(next));
                    next = *jump + 1;
                }
                Op::For(var, expr) => {
                    let Value::Array(values) = env.eval(world, expr)? else {
                        bail!("for expects an array")
                    };
                    let mut items = values.into_iter();
                    if let Some(first) = items.next() {
                        env.scopes.push(HashMap::from([(var.clone(), first)]));
                        self.stack.push(Block::Loop(items));
                    } else {
                        next = *jump;
                    }
                }
                Op::End => match &self.code[*jump].op {
                    Op::Setup(..) => {
                        let Some(Block::Call(return_to)) = self.stack.pop() else {
                            unreachable!()
                        };
                        env.scopes.pop();
                        next = return_to;
                    }
                    Op::For(var, _) => {
                        let Some(Block::Loop(items)) = self.stack.last_mut() else {
                            unreachable!()
                        };
                        env.scopes.pop();
                        if let Some(item) = items.next() {
                            env.scopes.push(HashMap::from([(var.clone(), item)]));
                            next = *jump + 1;
                        } else {
                            self.stack.pop();
                        }
                    }
                    _ => {}
                },
                Op::Do(name, expr) => {
                    let args = env.eval(world, expr)?;
                    let command = world.resource::<Commands>().0[name];
                    let value = command(world, args)?;
                    env.bind("result", value.clone())?;
                    self.output(world, value)?;
                }
                Op::Checkpoint(name, fields) => {
                    let mut saved = Vec::new();
                    let mut bytes = 0;
                    for field in fields {
                        let slot = env.slot(world, field)?;
                        let value = slot.read(world)?;
                        bytes += serde_json::to_vec(&value)?.len();
                        ensure!(bytes <= 4 * 1024 * 1024, "checkpoint exceeds 4 MiB");
                        saved.push((slot, value));
                    }
                    let mut checkpoints = world.resource_mut::<Checkpoints>();
                    ensure!(
                        checkpoints.0.contains_key(name) || checkpoints.0.len() < 32,
                        "checkpoint limit reached"
                    );
                    checkpoints.0.insert(name.clone(), saved);
                }
                Op::Reset(name) => {
                    let saved = world
                        .resource::<Checkpoints>()
                        .0
                        .get(name)
                        .with_context(|| format!("no checkpoint `{name}` in this game"))?
                        .clone();
                    for (slot, _) in &saved {
                        slot.read(world)?;
                    }
                    for (slot, value) in saved {
                        slot.write(world, "", value, true)?;
                    }
                }
                Op::Pause => {
                    checked(step::pause(In(None), world))?;
                }
                Op::Resume => {
                    checked(step::resume(In(None), world))?;
                }
                Op::Step(expr) | Op::Wait(expr) => {
                    let n = frames(env.eval(world, expr)?)?;
                    if matches!(op, Op::Step(_)) {
                        ensure!(
                            world.resource::<step::Stepper>().remaining == 0,
                            "already stepping"
                        );
                        checked(step::step(In(Some(json!({"frames": n}))), world))?;
                        self.stepping = true;
                    }
                    self.pending = Some(Pending::Frames(n));
                }
                Op::Until {
                    condition, limit, ..
                } => {
                    let n = frames(env.eval(world, limit)?)?;
                    let obs = env.observe(world, condition, true)?;
                    self.check(world, obs, Some(n))?;
                }
                Op::Key(key, state, queue) => {
                    let key = env.eval(world, key)?;
                    let key = input::normalize_key(
                        key.as_str().context("expected a key name")?.to_owned(),
                    );
                    let params = json!({"key":key, "state":state});
                    let result = checked(
                        world
                            .run_system_once_with(input::inject_key, Some(params))
                            .map_err(|e| anyhow!("{e}"))?,
                    )?;
                    if *state == "press" {
                        self.held.insert(key);
                    } else {
                        self.held.remove(&key);
                    }
                    if !queue {
                        self.pending =
                            Some(Pending::Frames(frames(result["horizon_frames"].clone())?));
                    }
                }
                Op::Click(expr) => {
                    let params = json!({"position":env.eval(world, expr)?});
                    let result = checked(
                        world
                            .run_system_once_with(input::inject_mouse, Some(params))
                            .map_err(|e| anyhow!("{e}"))?,
                    )?;
                    self.pending = Some(Pending::Frames(frames(result["horizon_frames"].clone())?));
                }
                Op::Screenshot(expr) | Op::Record(expr, _) => {
                    let path = env.eval(world, expr)?;
                    let path = self
                        .cwd
                        .join(path.as_str().context("expected a quoted output path")?);
                    if let Op::Record(_, high) = op {
                        let quality = if *high { "high" } else { "normal" };
                        checked(record::start_method(
                            In(Some(json!({"path":path,"quality":quality}))),
                            world,
                        ))?;
                        self.recording = true;
                    } else {
                        let id =
                            checked(screenshot::request(In(Some(json!({"path":path}))), world))?;
                        self.pending = Some(Pending::Screenshot(id));
                    }
                }
                Op::Stop => {
                    ensure!(self.recording, "no recording started by this script");
                    checked(record::stop_method(In(None), world))?;
                    self.pending = Some(Pending::Recording);
                }
            }
            if self.pending.is_some() {
                return Ok(false);
            }
            self.pc = next;
        }
        if self.recording {
            self.pc -= 1;
            bail!("missing record stop");
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
