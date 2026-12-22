//! Runs one agent snippet in its own QuickJS runtime (TypeScript `quickjsSandbox.ts`):
//! no network, files, modules, or timers; a heap cap, a stack cap, a CPU limit per
//! synchronous slice, a wall deadline, and a ceiling on API calls.
//!
//! The runtime lives on its own thread. It hands every batch of API calls the snippet
//! queued (a wave, so `Promise.all` runs concurrently) to the async caller and waits for the
//! answers. Dropping the caller's future stops the guest at its next interrupt check.
//!
//! TypeScript runs QuickJS as WASM; this is the native engine.
//!
//! What a snippet can reach is up to its [`Host`]: Code Mode gives it Saint's tools, the
//! desktop browser gives it one page.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use rquickjs::context::EvalOptions;
use rquickjs::promise::PromiseState;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Promise, Runtime};
use serde_json::{json, Value};

pub const MAX_CODE_BYTES: usize = 64 * 1024;
const MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;
const CPU_SLICE_MS: u64 = 2_000;
const MAX_RPC_CALLS: usize = 50;
const RPC_CONCURRENCY: usize = 8;
/// How long past its deadline a guest that does not reach an interrupt check is waited for.
const ABANDON_AFTER: Duration = Duration::from_secs(1);
const MAX_LOG_CHARS: usize = 4 * 1024;

/// The world a snippet runs in.
#[derive(Clone)]
pub struct Host {
    /// Defines `globalThis.__saintApi` and `globalThis.console`, and evaluates to the function
    /// that settles a call. It must delete the host functions it takes.
    pub bootstrap: Cow<'static, str>,
    /// Turns the wrapped snippet into plain JavaScript, or returns its syntax error.
    pub prepare: fn(&str) -> Result<String, String>,
    /// Stack of the snippet's thread, which `prepare` also runs on.
    pub stack_bytes: usize,
}

/// One `api.*` call the snippet made.
#[derive(Debug, Clone)]
pub struct RpcRequest {
    /// `api.connectors.*` rather than `api.saint.*`.
    pub connectors: bool,
    pub namespace: String,
    pub method: String,
    pub args: Value,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub timeout_ms: u64,
    pub cpu_slice_ms: u64,
    pub memory_bytes: usize,
    pub max_rpc_calls: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            cpu_slice_ms: CPU_SLICE_MS,
            memory_bytes: MEMORY_LIMIT_BYTES,
            max_rpc_calls: MAX_RPC_CALLS,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}

fn failure(code: &'static str, message: impl Into<String>) -> Failure {
    Failure {
        code,
        message: message.into(),
    }
}

fn timed_out(limits: Limits) -> Failure {
    failure(
        "execution_timeout",
        format!("Execution timed out after {}ms.", limits.timeout_ms),
    )
}

#[derive(Debug)]
pub struct Outcome {
    /// The returned value; `None` when the snippet returned `undefined`.
    pub result: Result<Option<Value>, Failure>,
    pub logs: Vec<String>,
    pub rpc_calls: usize,
    pub duration_ms: u64,
}

struct QueuedCall {
    id: u32,
    connectors: bool,
    namespace: String,
    method: String,
    args_json: String,
}

type Answer = Result<Option<String>, String>;

struct Wave {
    calls: Vec<QueuedCall>,
    /// `None` when the deadline passed before every call answered.
    reply: std::sync::mpsc::Sender<Option<Vec<(u32, Answer)>>>,
}

/// Stops the guest when the request that runs it is cancelled.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub async fn execute<F, Fut>(host: Host, code: String, limits: Limits, invoke: F) -> Outcome
where
    F: Fn(RpcRequest) -> Fut,
    Fut: Future<Output = Result<Option<Value>, String>>,
{
    let started = Instant::now();
    if code.len() > MAX_CODE_BYTES {
        return Outcome {
            result: Err(failure(
                "code_too_large",
                format!(
                    "Code size ({} bytes) exceeds maximum allowed {MAX_CODE_BYTES} bytes.",
                    code.len()
                ),
            )),
            logs: Vec::new(),
            rpc_calls: 0,
            duration_ms: 0,
        };
    }
    let deadline = started + Duration::from_millis(limits.timeout_ms);
    let stopped = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(stopped.clone());
    let (waves, mut queued) = tokio::sync::mpsc::unbounded_channel::<Wave>();
    let (report, guest) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("saint-code-mode".to_string())
        .stack_size(host.stack_bytes)
        .spawn(move || {
            let _ = report.send(run_guest(host, &code, limits, deadline, &stopped, &waves));
        });
    if let Err(error) = spawned {
        return Outcome {
            result: Err(failure(
                "runtime_error",
                format!("Sandbox failed to start: {error}"),
            )),
            logs: Vec::new(),
            rpc_calls: 0,
            duration_ms: 0,
        };
    }

    let run = async {
        while let Some(wave) = queued.recv().await {
            let invoke = &invoke;
            let answers =
                futures_util::stream::iter(wave.calls.into_iter().map(|call| async move {
                    let args = match serde_json::from_str::<Value>(&call.args_json) {
                        Ok(args) if args.is_object() => args,
                        Ok(_) => json!({}),
                        Err(_) => {
                            let error = "Invalid JSON arguments passed to API call.".to_string();
                            return (call.id, Err(error));
                        }
                    };
                    let answer = invoke(RpcRequest {
                        connectors: call.connectors,
                        namespace: call.namespace,
                        method: call.method,
                        args,
                    })
                    .await;
                    (call.id, answer.map(|value| value.map(|v| v.to_string())))
                }))
                .buffered(RPC_CONCURRENCY)
                .collect::<Vec<_>>();
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(50));
            let answers = tokio::time::timeout(wait, answers).await.ok();
            if wave.reply.send(answers).is_err() {
                break;
            }
        }
        guest.await.unwrap_or_else(|error| {
            let crashed = failure("runtime_error", format!("Sandbox failed: {error}"));
            (Err(crashed), Vec::new(), 0)
        })
    };
    // The engine checks for interrupts between calls, so one long built-in call can hold the
    // guest past its deadline. The request does not wait for that.
    let give_up = deadline + ABANDON_AFTER;
    let (result, logs, rpc_calls) = tokio::time::timeout_at(give_up.into(), run)
        .await
        .unwrap_or_else(|_| (Err(timed_out(limits)), Vec::new(), 0));
    Outcome {
        result,
        logs,
        rpc_calls,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

type GuestReport = (Result<Option<Value>, Failure>, Vec<String>, usize);

fn run_guest(
    host: Host,
    code: &str,
    limits: Limits,
    deadline: Instant,
    stopped: &Arc<AtomicBool>,
    waves: &tokio::sync::mpsc::UnboundedSender<Wave>,
) -> GuestReport {
    let guest = Guest {
        host,
        limits,
        deadline,
        slice_end: Rc::new(Cell::new(deadline)),
        interrupted: Rc::new(Cell::new(false)),
        logs: Rc::default(),
        queued: Rc::default(),
        rpc_calls: Cell::new(0),
    };
    let result = guest.run(code, stopped, waves);
    let logs = guest.logs.take();
    (result, logs, guest.rpc_calls.get())
}

/// Calls queued since the last wave.
#[derive(Default)]
struct Queue {
    calls: Vec<QueuedCall>,
    /// Every queued call, also those past the ceiling, which are counted but not kept.
    count: usize,
    bytes: usize,
}

struct Guest {
    host: Host,
    limits: Limits,
    deadline: Instant,
    slice_end: Rc<Cell<Instant>>,
    interrupted: Rc<Cell<bool>>,
    logs: Rc<RefCell<Vec<String>>>,
    queued: Rc<RefCell<Queue>>,
    rpc_calls: Cell<usize>,
}

impl Guest {
    fn run(
        &self,
        code: &str,
        stopped: &Arc<AtomicBool>,
        waves: &tokio::sync::mpsc::UnboundedSender<Wave>,
    ) -> Result<Option<Value>, Failure> {
        let engine = |error: rquickjs::Error| failure("runtime_error", format!("Engine: {error}"));
        let runtime = Runtime::new().map_err(engine)?;
        runtime.set_memory_limit(self.limits.memory_bytes);
        runtime.set_max_stack_size(MAX_STACK_BYTES);
        let (slice_end, interrupted) = (self.slice_end.clone(), self.interrupted.clone());
        let stopped = stopped.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let stop = stopped.load(Ordering::Relaxed) || Instant::now() > slice_end.get();
            if stop {
                interrupted.set(true);
            }
            stop
        })));
        let context = Context::full(&runtime).map_err(engine)?;
        context.with(|ctx| self.run_in(&ctx, code, waves))
    }

    fn arm_slice(&self) {
        let end = Instant::now() + Duration::from_millis(self.limits.cpu_slice_ms);
        self.slice_end.set(end.min(self.deadline));
    }

    /// The failure for an error the engine raised: a limit when one was hit.
    fn engine_failure(&self, message: String) -> Failure {
        if !self.interrupted.get() {
            return failure("runtime_error", message);
        }
        if Instant::now() >= self.deadline {
            return timed_out(self.limits);
        }
        failure(
            "cpu_limit_exceeded",
            format!(
                "CPU slice limit ({}ms) exceeded while executing synchronous code.",
                self.limits.cpu_slice_ms
            ),
        )
    }

    /// Runs promise continuations until none is ready.
    fn pump(&self, ctx: &Ctx<'_>) -> Result<(), Failure> {
        self.arm_slice();
        let drained = ctx.drain_jobs();
        if self.interrupted.get() {
            return Err(self.engine_failure(String::new()));
        }
        drained.map_err(|error| failure("runtime_error", error.to_string()))
    }

    fn install_host_functions(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        let queue = self.queued.clone();
        let limits = self.limits;
        let rpc = move |ctx: Ctx<'_>,
                        id: u32,
                        root: String,
                        namespace: String,
                        method: String,
                        args_json: String|
              -> rquickjs::Result<()> {
            let mut queue = queue.borrow_mut();
            queue.count += 1;
            // The guest's heap cap does not cover these copies, so they get their own.
            queue.bytes += args_json.len() + namespace.len() + method.len();
            if queue.bytes > limits.memory_bytes {
                return Err(rquickjs::Exception::throw_range(
                    &ctx,
                    "out of memory: API call arguments exceed the sandbox memory limit",
                ));
            }
            if queue.count <= limits.max_rpc_calls {
                queue.calls.push(QueuedCall {
                    id,
                    connectors: root == "connectors",
                    namespace,
                    method,
                    args_json,
                });
            }
            Ok(())
        };
        ctx.globals()
            .set("__saintHostRpc", Function::new(ctx.clone(), rpc)?)?;

        let logs = self.logs.clone();
        let written = Cell::new(0);
        let log = move |level: String, text: String| {
            if written.get() >= MAX_LOG_CHARS {
                return;
            }
            let line = if level == "log" {
                text
            } else {
                format!("[{level}] {text}")
            };
            let clipped = clip(&line, MAX_LOG_CHARS - written.get());
            written.set(written.get() + clipped.chars().count());
            logs.borrow_mut().push(clipped);
        };
        ctx.globals()
            .set("__saintHostLog", Function::new(ctx.clone(), log)?)
    }

    fn run_in(
        &self,
        ctx: &Ctx<'_>,
        code: &str,
        waves: &tokio::sync::mpsc::UnboundedSender<Wave>,
    ) -> Result<Option<Value>, Failure> {
        let boot = |error: CaughtError<'_>| {
            failure(
                "runtime_error",
                format!("Bootstrap error: {}", describe_error(error)),
            )
        };
        self.arm_slice();
        self.install_host_functions(ctx).catch(ctx).map_err(boot)?;
        let settle: Function<'_> = eval(ctx, &self.host.bootstrap).catch(ctx).map_err(boot)?;
        let api: rquickjs::Value<'_> = eval(ctx, "globalThis.__saintApi")
            .catch(ctx)
            .map_err(boot)?;
        let console: rquickjs::Value<'_> =
            eval(ctx, "globalThis.console").catch(ctx).map_err(boot)?;

        let main = self.compile(ctx, code)?;
        self.arm_slice();
        let promise: Promise<'_> = main
            .call((api, console))
            .catch(ctx)
            .map_err(|error| self.engine_failure(describe_error(error)))?;
        self.pump(ctx)?;

        loop {
            match promise.state() {
                PromiseState::Resolved | PromiseState::Rejected => {
                    return self.settled(ctx, &promise)
                }
                PromiseState::Pending => {}
            }
            let queue = self.queued.take();
            if queue.count == 0 {
                return Err(failure(
                    "deadlocked_promise",
                    "Script awaited a Promise that never settled and has no pending API calls.",
                ));
            }
            if Instant::now() >= self.deadline {
                return Err(timed_out(self.limits));
            }
            let total = self.rpc_calls.get() + queue.count;
            if total > self.limits.max_rpc_calls {
                return Err(failure(
                    "rpc_budget_exceeded",
                    format!(
                        "Script queued {total} API calls, exceeding the per-execution limit of {}. Narrow or batch queries.",
                        self.limits.max_rpc_calls
                    ),
                ));
            }
            self.rpc_calls.set(total);
            let (reply, answered) = std::sync::mpsc::channel();
            let wave = Wave {
                calls: queue.calls,
                reply,
            };
            // Either side fails only when the request was cancelled; nobody reads the result.
            let cancelled = || failure("runtime_error", "The request was cancelled.");
            waves.send(wave).map_err(|_| cancelled())?;
            let Some(answers) = answered.recv().map_err(|_| cancelled())? else {
                return Err(failure(
                    "execution_timeout",
                    format!(
                        "Execution timed out after {}ms while awaiting API calls.",
                        self.limits.timeout_ms
                    ),
                ));
            };
            self.arm_slice();
            for (id, answer) in answers {
                let (ok, payload) = match answer {
                    Ok(value) => (true, value),
                    Err(message) => (false, Some(message)),
                };
                let payload = rquickjs::function::Opt(payload);
                settle
                    .call::<_, ()>((id, ok, payload))
                    .catch(ctx)
                    .map_err(|error| self.engine_failure(describe_error(error)))?;
            }
            self.pump(ctx)?;
        }
    }

    /// The snippet as `async (api, console) => …`: a single expression is returned, or
    /// called when it is a function; anything else is a function body.
    fn compile<'js>(&self, ctx: &Ctx<'js>, code: &str) -> Result<Function<'js>, Failure> {
        let code = code.trim();
        let mut expressions = Vec::new();
        // A leading `{` opens a block, not an object.
        if !skip_trivia(code).starts_with('{') {
            expressions.push(code);
            // `(…); // comment`: the expression ends at a `;` with only trivia after it.
            expressions.extend(
                code.rmatch_indices(';')
                    .take(64)
                    .filter(|(at, _)| skip_trivia(&code[at + 1..]).is_empty())
                    .map(|(at, _)| &code[..at]),
            );
        }
        for expression in expressions {
            let calls_functions = expression.contains("=>") || expression.contains("function");
            let source = format!(
                "(async (api, console) => {{ const __saintValue = (\n{expression}\n); return {calls_functions} && typeof __saintValue === \"function\" ? await __saintValue(api, console) : __saintValue; }})"
            );
            if let Some(main) = (self.host.prepare)(&source)
                .ok()
                .and_then(|source| eval::<Function<'js>>(ctx, &source).catch(ctx).ok())
            {
                return Ok(main);
            }
            // The parser has no interrupt check of its own.
            if Instant::now() > self.slice_end.get() {
                self.interrupted.set(true);
                return Err(self.engine_failure(String::new()));
            }
        }
        let source = (self.host.prepare)(&format!("(async (api, console) => {{\n{code}\n}})"))
            .map_err(|message| failure("code_invalid", message))?;
        eval(ctx, &source).catch(ctx).map_err(|error| {
            let message = describe_error(error);
            if self.interrupted.get() || !message.starts_with("SyntaxError") {
                return self.engine_failure(message);
            }
            failure("code_invalid", message)
        })
    }

    fn settled<'js>(
        &self,
        ctx: &Ctx<'js>,
        promise: &Promise<'js>,
    ) -> Result<Option<Value>, Failure> {
        // Serializing can run the snippet's own `toJSON`.
        self.arm_slice();
        let json = promise
            .result::<rquickjs::Value<'js>>()
            .unwrap_or_else(|| Err(rquickjs::Error::Unknown))
            .and_then(|value| ctx.json_stringify(value))
            .and_then(|json| json.map(|json| json.to_string()).transpose())
            .catch(ctx)
            .map_err(|error| self.engine_failure(describe_error(error)))?;
        json.map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(|error| failure("runtime_error", format!("Unreadable result: {error}")))
    }
}

/// `text` cut to `max` characters, marked when something is missing.
pub fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Evaluates a sloppy-mode script, like the TypeScript sandbox.
fn eval<'js, V: rquickjs::FromJs<'js>>(ctx: &Ctx<'js>, source: &str) -> rquickjs::Result<V> {
    let mut options = EvalOptions::default();
    options.strict = false;
    ctx.eval_with_options(source, options)
}

/// `Name: message` of a thrown error, or the thrown value itself.
fn describe_error(error: CaughtError<'_>) -> String {
    match error {
        CaughtError::Exception(exception) => {
            let name = exception
                .as_object()
                .get::<_, String>("name")
                .unwrap_or_else(|_| "Error".to_string());
            format!("{name}: {}", exception.message().unwrap_or_default())
        }
        CaughtError::Value(value) => value
            .as_string()
            .and_then(|text| text.to_string().ok())
            .or_else(|| {
                value
                    .ctx()
                    .json_stringify(value.clone())
                    .ok()
                    .flatten()?
                    .to_string()
                    .ok()
            })
            .unwrap_or_else(|| "undefined".to_string()),
        CaughtError::Error(error) => error.to_string(),
    }
}

/// What is left after leading whitespace, comments, and `;`.
fn skip_trivia(mut code: &str) -> &str {
    loop {
        code = code.trim_start_matches(|c: char| c.is_whitespace() || c == ';');
        if let Some(comment) = code.strip_prefix("//") {
            code = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = code.strip_prefix("/*") {
            match comment.split_once("*/") {
                Some((_, rest)) => code = rest,
                None => return code,
            }
        } else {
            return code;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Host = Host {
        bootstrap: Cow::Borrowed("globalThis.console = {}; (() => {})"),
        prepare: |source| Ok(source.to_string()),
        stack_bytes: 8 * 1024 * 1024,
    };

    #[tokio::test]
    async fn dropping_the_request_stops_the_guest() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (waves, _queued) = tokio::sync::mpsc::unbounded_channel();
        let deadline = Instant::now() + Duration::from_secs(60);
        let guest = tokio::task::spawn_blocking({
            let stopped = stopped.clone();
            let limits = Limits {
                cpu_slice_ms: 60_000,
                ..Limits::default()
            };
            move || run_guest(HOST, "while (true) {}", limits, deadline, &stopped, &waves)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(StopOnDrop(stopped));
        let report = tokio::time::timeout(Duration::from_secs(10), guest).await;
        assert!(report.expect("the guest must stop").unwrap().0.is_err());
    }
}
