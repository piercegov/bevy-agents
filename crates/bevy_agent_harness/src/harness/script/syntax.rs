//! One command per line. Compile and link the whole program before any effects.
//! The CLI expands includes. The game never opens a source file.
use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::Line;

#[derive(Debug)]
pub(super) enum Expr {
    Literal(Value),
    Variable(String),
    Index(Box<Expr>, Value),
    Named(Box<Expr>),
    Read(Field),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    All(Vec<String>),
    Nearest(String, Box<Expr>),
    Len(Box<Expr>),
    Range(Box<Expr>),
    Exists(Box<Expr>),
    Binary(Box<Expr>, &'static str, Box<Expr>),
}

#[derive(Debug)]
pub(super) struct Field {
    pub entity: Option<Box<Expr>>,
    pub name: String,
    pub path: String,
}

#[derive(Debug)]
pub(super) enum Op {
    Let(String, Expr, bool),
    Set(Field, Expr, bool),
    Print(Expr),
    Assert(Expr),
    If(Expr),
    Else,
    For(String, Expr),
    End,
    Setup(String, Vec<String>),
    Call(String, Vec<Expr>),
    Do(String, Expr),
    Checkpoint(String, Vec<Field>),
    Reset(String),
    Pause,
    Resume,
    Step(Expr),
    Wait(Expr),
    Until {
        condition: Expr,
        limit: Expr,
        step: bool,
    },
    Key(Expr, &'static str, bool),
    Click(Expr),
    Screenshot(Expr),
    Record(Expr, bool),
    Stop,
}

pub(super) struct Instruction {
    pub line: Line,
    pub op: Op,
    /// Branch target or matching block boundary.
    pub jump: usize,
}

pub(super) fn compile(lines: Vec<Line>) -> Result<Vec<Instruction>> {
    let mut code: Vec<Instruction> = Vec::new();
    let mut blocks = Vec::new();
    let mut setups = HashMap::new();
    for line in lines {
        let at = code.len();
        let mut parse = || -> Result<_> {
            let mut parser = Parser {
                rest: line.command.trim(),
                budget: 128,
            };
            let op = parser.command()?;
            ensure!(parser.done(), "unexpected trailing input `{}`", parser.rest);
            let mut jump = 0;
            match &op {
                Op::Setup(name, _) => {
                    ensure!(blocks.is_empty(), "define setups at top level");
                    ensure!(
                        setups.insert(name.clone(), at).is_none(),
                        "duplicate setup `{name}`"
                    );
                    blocks.push(at);
                }
                Op::If(_) | Op::For(..) => blocks.push(at),
                Op::Else => {
                    let start = blocks.pop().context("else without if")?;
                    ensure!(matches!(code[start].op, Op::If(_)), "else without if");
                    code[start].jump = at + 1;
                    blocks.push(at);
                }
                Op::End => {
                    let start = blocks.pop().context("unexpected end")?;
                    code[start].jump = at + 1;
                    jump = start;
                }
                _ => {}
            }
            Ok((op, jump))
        };
        let (op, jump) = parse().with_context(|| line.clone())?;
        code.push(Instruction { line, op, jump });
    }
    if let Some(i) = blocks.pop() {
        return Err(anyhow::anyhow!("missing end").context(code[i].line.clone()));
    }
    for i in 0..code.len() {
        if let Op::Call(name, args) = &code[i].op {
            let target = setups
                .get(name)
                .with_context(|| format!("unknown setup `{name}`"))
                .with_context(|| code[i].line.clone())?;
            let Op::Setup(_, params) = &code[*target].op else {
                unreachable!()
            };
            if params.len() != args.len() {
                return Err(anyhow::anyhow!(
                    "setup `{name}` expects {} arguments, got {}",
                    params.len(),
                    args.len()
                )
                .context(code[i].line.clone()));
            }
            code[i].jump = *target;
        }
    }
    ensure!(!code.is_empty(), "empty script");
    Ok(code)
}

struct Parser<'a> {
    rest: &'a str,
    // Also bounds recursive descent and subsequent evaluation/drop depth.
    budget: usize,
}

impl<'a> Parser<'a> {
    fn eat(&mut self, s: &str) -> bool {
        self.rest = self.rest.trim_start();
        if let Some(tail) = self.rest.strip_prefix(s) {
            self.rest = tail;
            true
        } else {
            false
        }
    }

    fn done(&mut self) -> bool {
        self.rest = self.rest.trim_start();
        self.rest.starts_with('#') || self.rest.is_empty()
    }

    fn expect(&mut self, s: &str) -> Result<()> {
        ensure!(self.eat(s), "expected `{s}` before `{}`", self.rest);
        Ok(())
    }

    fn name(&mut self) -> Result<&'a str> {
        let s = self.rest.trim_start();
        let n = s
            .find(|c: char| !c.is_alphanumeric() && c != '_' && c != ':')
            .unwrap_or(s.len());
        ensure!(n > 0, "expected a name before `{s}`");
        self.rest = &s[n..];
        Ok(&s[..n])
    }

    fn list<T>(
        &mut self,
        end: &str,
        mut item: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut values = Vec::new();
        if !self.eat(end) {
            loop {
                values.push(item(self)?);
                if self.eat(end) {
                    break;
                }
                self.expect(",")?;
            }
        }
        Ok(values)
    }

    fn literal(&mut self) -> Result<Value> {
        self.rest = self.rest.trim_start();
        // A numeric token can end at a closing parenthesis or an infix
        // operator, neither of which delimits a JSON stream value.
        if !self.rest.starts_with('"') {
            let mut n = 0;
            for (i, byte) in self.rest.bytes().enumerate() {
                let sign = matches!(byte, b'+' | b'-')
                    && (i == 0 || matches!(self.rest.as_bytes()[i - 1], b'e' | b'E'));
                if !(sign || byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E')) {
                    break;
                }
                n += 1;
            }
            let number = serde_json::from_str(&self.rest[..n])
                .context("expected JSON number or quoted string")?;
            self.rest = &self.rest[n..];
            return Ok(number);
        }
        let mut stream = serde_json::Deserializer::from_str(self.rest).into_iter::<Value>();
        let value = stream.next().context("expected a JSON literal")??;
        self.rest = &self.rest[stream.byte_offset()..];
        Ok(value)
    }

    fn field(&mut self, entity: Option<Box<Expr>>, name: &str) -> Result<Field> {
        let start = self.rest;
        while self.rest.starts_with(['.', '[']) {
            if self.eat(".") {
                self.name()?;
            } else {
                self.expect("[")?;
                self.name()?
                    .parse::<usize>()
                    .context("expected array index")?;
                self.expect("]")?;
            }
        }
        let path = start[..start.len() - self.rest.len()].to_owned();
        Ok(Field {
            entity,
            name: name.to_owned(),
            path,
        })
    }

    fn target(&mut self) -> Result<Field> {
        let Expr::Read(field) = self.atom()? else {
            bail!("expected Resource.field or @Name.Component.field")
        };
        Ok(field)
    }

    fn atom(&mut self) -> Result<Expr> {
        use Expr::*;
        ensure!(self.budget > 0, "expression too complex");
        self.budget -= 1;
        if self.eat("(") {
            let e = self.expr()?;
            self.expect(")")?;
            return Ok(e);
        }
        if self.eat("[") {
            return Ok(Array(self.list("]", Self::expr)?));
        }
        if self.eat("{") {
            return Ok(Object(self.list("}", |p| {
                let key = p
                    .literal()?
                    .as_str()
                    .context("quote object keys")?
                    .to_owned();
                p.expect(":")?;
                Ok((key, p.expr()?))
            })?));
        }
        if self.rest.starts_with(['@', '$']) {
            let mut base = if self.eat("@") {
                Named(Box::new(Literal(Value::from(self.name()?))))
            } else {
                self.expect("$")?;
                Variable(self.name()?.into())
            };
            while self.eat("[") {
                ensure!(self.budget > 0, "expression too complex");
                self.budget -= 1;
                let index = self.literal()?;
                ensure!(
                    index.is_u64() || index.is_string(),
                    "expected an index or string key"
                );
                self.expect("]")?;
                base = Index(Box::new(base), index);
            }
            return if self.eat(".") {
                let component = self.name()?;
                Ok(Read(self.field(Some(Box::new(base)), component)?))
            } else {
                Ok(base)
            };
        }
        if self.rest.starts_with(['"', '-']) || self.rest.starts_with(|c: char| c.is_ascii_digit())
        {
            return Ok(Literal(self.literal()?));
        }
        let name = self.name()?;
        if matches!(name, "true" | "false" | "null") {
            return Ok(Literal(serde_json::from_str(name)?));
        }
        if !self.rest.starts_with('(') {
            return Ok(Read(self.field(None, name)?));
        }
        self.expect("(")?;
        if name == "all" {
            let names = self.list(")", |p| Ok(p.name()?.into()))?;
            ensure!(!names.is_empty(), "all requires at least one component");
            return Ok(All(names));
        }
        let component = if name == "nearest" {
            let component = self.name()?;
            self.expect(",")?;
            component
        } else {
            ""
        };
        let arg = Box::new(self.expr()?);
        self.expect(")")?;
        Ok(match name {
            "nearest" => Nearest(component.into(), arg),
            "named" => Named(arg),
            "len" => Len(arg),
            "range" => Range(arg),
            "exists" => Exists(arg),
            _ => bail!("unknown function `{name}`"),
        })
    }

    fn expr(&mut self) -> Result<Expr> {
        self.binary(1)
    }

    fn binary(&mut self, min: u8) -> Result<Expr> {
        let mut left = self.atom()?;
        loop {
            self.rest = self.rest.trim_start();
            let Some((op, prec)) = [
                ("==", 1),
                ("!=", 1),
                ("<=", 1),
                (">=", 1),
                ("<", 1),
                (">", 1),
                ("+", 2),
                ("-", 2),
                ("*", 3),
                ("/", 3),
            ]
            .into_iter()
            .find(|(op, prec)| *prec >= min && self.rest.starts_with(op)) else {
                break;
            };
            self.expect(op)?;
            left = Expr::Binary(Box::new(left), op, Box::new(self.binary(prec + 1)?));
        }
        Ok(left)
    }

    fn command(&mut self) -> Result<Op> {
        use Op::*;
        let word = self.name()?;
        Ok(match word {
            "let" | "param" => {
                let name = self.name()?;
                self.expect("=")?;
                Let(name.into(), self.expr()?, word == "param")
            }
            "set" | "insert" => {
                let field = self.target()?;
                ensure!(
                    word != "insert" || field.path.is_empty(),
                    "insert a whole component or resource"
                );
                self.expect("=")?;
                Set(field, self.expr()?, word == "insert")
            }
            "assert" => Assert(self.expr()?),
            "print" => Print(self.expr()?),
            "if" => If(self.expr()?),
            "else" => Else,
            "end" => End,
            "for" => {
                let var = self.name()?;
                ensure!(self.name()? == "in", "expected for name in expression");
                For(var.into(), self.expr()?)
            }
            "setup" | "call" => {
                let name = self.name()?.into();
                self.expect("(")?;
                if word == "setup" {
                    let params = self.list(")", |p| Ok(p.name()?.to_owned()))?;
                    for (i, param) in params.iter().enumerate() {
                        ensure!(i < 128, "too many setup parameters");
                        ensure!(
                            !params[..i].contains(param),
                            "duplicate parameter `{param}`"
                        );
                    }
                    Setup(name, params)
                } else {
                    Call(name, self.list(")", Self::expr)?)
                }
            }
            "do" => Do(
                self.name()?.into(),
                if self.done() {
                    Expr::Literal(Value::Null)
                } else {
                    self.expr()?
                },
            ),
            "checkpoint" => {
                let name = self.name()?.into();
                let mut fields = vec![self.target()?];
                while self.eat(",") {
                    fields.push(self.target()?);
                }
                ensure!(
                    fields.iter().all(|f| f.path.is_empty()),
                    "checkpoint whole components or resources"
                );
                Checkpoint(name, fields)
            }
            "reset" => Reset(self.name()?.into()),
            "pause" => Pause,
            "resume" => Resume,
            "step" | "wait" if self.eat("until") => {
                let condition = self.expr()?;
                self.expect("within")?;
                Until {
                    condition,
                    limit: self.expr()?,
                    step: word == "step",
                }
            }
            "step" => Step(self.expr()?),
            "wait" => Wait(self.expr()?),
            "key" | "queue" => {
                let state = if self.eat("--down") {
                    "press"
                } else if self.eat("--up") {
                    "release"
                } else {
                    "tap"
                };
                self.rest = self.rest.trim_start();
                let key = if self.rest.starts_with(['$', '"']) {
                    self.atom()?
                } else {
                    Expr::Literal(Value::from(self.name()?))
                };
                Key(key, state, word == "queue")
            }
            "click" => Click(self.expr()?),
            "screenshot" => Screenshot(self.expr()?),
            "record" => match self.name()? {
                "start" => Record(self.expr()?, self.eat("high")),
                "stop" => Stop,
                _ => bail!("expected record start or record stop"),
            },
            _ => bail!("unknown command `{word}`"),
        })
    }
}
