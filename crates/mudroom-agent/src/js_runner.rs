//! Hermetic pure-Rust `boa_engine` JS isolate runner for Mudroom workflows.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boa_engine::builtins::promise::PromiseState;
use boa_engine::job::{Job, JobExecutor, SimpleJobExecutor};
use boa_engine::module::{Module, ModuleLoader, Referrer};
use boa_engine::object::builtins::JsPromise;
use boa_engine::property::Attribute;
use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Script,
    Source, js_string,
};
use mudroom_api::generated::HostRpcError;
use serde_json::Value;
use thiserror::Error;

use crate::ask::{ActiveClock, AskError, AskRequest, AskRuntime};
use crate::host::AgentHostClient;

const SDK_MUD_JS: &str = include_str!("../../../sdk/js/mud.js");
const SDK_IMG_JS: &str = include_str!("../../../sdk/js/img.js");

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct SessionBridge {
    host: AgentHostClient,
    ask: Option<Arc<AskRuntime>>,
    clock: ActiveClock,
    max_active_wall: Duration,
    cancel: Arc<AtomicBool>,
    logs: Arc<Mutex<Vec<String>>>,
}

thread_local! {
    static SESSION_BRIDGES: RefCell<HashMap<u64, Arc<SessionBridge>>> = RefCell::new(HashMap::new());
}

struct SessionBridgeGuard {
    session_id: u64,
}

impl SessionBridgeGuard {
    fn insert(bridge: Arc<SessionBridge>) -> Self {
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        SESSION_BRIDGES.with(|cell| {
            cell.borrow_mut().insert(session_id, bridge);
        });
        Self { session_id }
    }
}

impl Drop for SessionBridgeGuard {
    fn drop(&mut self) {
        SESSION_BRIDGES.with(|cell| {
            cell.borrow_mut().remove(&self.session_id);
        });
    }
}

fn current_bridge(context: &Context) -> JsResult<Arc<SessionBridge>> {
    let Some(session_id) = context.get_data::<u64>().copied() else {
        return Err(JsNativeError::error()
            .with_message("mudroom sandbox bridge missing from context")
            .into());
    };
    SESSION_BRIDGES
        .with(|cell| cell.borrow().get(&session_id).cloned())
        .ok_or_else(|| {
            JsNativeError::error()
                .with_message("mudroom sandbox bridge inactive")
                .into()
        })
}

fn check_execution_guards(bridge: &SessionBridge) -> JsResult<()> {
    if bridge.cancel.load(Ordering::Relaxed) {
        return Err(JsNativeError::error()
            .with_message("CANCELLED: workflow execution cancelled")
            .into());
    }
    if bridge.clock.elapsed() > bridge.max_active_wall {
        return Err(JsNativeError::error()
            .with_message(format!(
                "LIMIT_EXCEEDED: active wall-time limit ({:?}) exceeded",
                bridge.max_active_wall
            ))
            .into());
    }
    Ok(())
}

/// Configuration for [`JsRunner::run`].
#[derive(Debug, Clone)]
pub struct JsRunConfig {
    pub max_loop_iterations: u64,
    pub max_recursion_depth: usize,
    pub max_stack_size: usize,
    pub max_active_wall_time: Duration,
    pub input: Option<Value>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl Default for JsRunConfig {
    fn default() -> Self {
        Self {
            max_loop_iterations: 50_000,
            max_recursion_depth: 256,
            max_stack_size: 1024 * 10,
            max_active_wall_time: Duration::from_secs(30),
            input: None,
            cancel: None,
        }
    }
}

/// Errors returned by [`JsRunner`].
#[derive(Debug, Error, Clone, PartialEq)]
pub enum JsRunError {
    #[error("JS_COMPILE_ERROR: {0}")]
    CompileError(String),
    #[error("JS_RUNTIME_ERROR: {0}")]
    RuntimeError(String),
    #[error("LIMIT_EXCEEDED: {0}")]
    LimitExceeded(String),
    #[error("CANCELLED: {0}")]
    Cancelled(String),
    #[error("HOST_RPC_ERROR: {0}")]
    HostRpc(String),
    #[error("ASK_ERROR: {0}")]
    Ask(#[from] AskError),
}

/// Result returned by a successful [`JsRunner`] invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct JsRunOutput {
    pub value: Value,
    pub logs: Vec<String>,
    pub active_elapsed: Duration,
    pub oracle_calls_used: usize,
    pub oracle_cost_usd: f64,
}

struct HermeticModuleLoader {
    mud_module: RefCell<Option<Module>>,
    img_module: RefCell<Option<Module>>,
}

impl HermeticModuleLoader {
    fn new() -> Self {
        Self {
            mud_module: RefCell::new(None),
            img_module: RefCell::new(None),
        }
    }
}

impl ModuleLoader for HermeticModuleLoader {
    async fn load_imported_module(
        self: Rc<Self>,
        _referrer: Referrer,
        specifier: JsString,
        context: &RefCell<&mut Context>,
    ) -> JsResult<Module> {
        let spec = specifier.to_std_string_escaped();
        match spec.as_str() {
            "./mud.js" | "mud.js" | "mud" | "@mudroom/mud" => {
                if let Some(existing) = self.mud_module.borrow().clone() {
                    return Ok(existing);
                }
                let src = Source::from_bytes(SDK_MUD_JS.as_bytes());
                let module = Module::parse(src, None, &mut context.borrow_mut())?;
                *self.mud_module.borrow_mut() = Some(module.clone());
                Ok(module)
            }
            "./img.js" | "img.js" | "img" | "@mudroom/img" => {
                if let Some(existing) = self.img_module.borrow().clone() {
                    return Ok(existing);
                }
                let src = Source::from_bytes(SDK_IMG_JS.as_bytes());
                let module = Module::parse(src, None, &mut context.borrow_mut())?;
                *self.img_module.borrow_mut() = Some(module.clone());
                Ok(module)
            }
            _ => Err(JsNativeError::error()
                .with_message(format!(
                    "hermetic sandbox: module import '{spec}' is denied"
                ))
                .into()),
        }
    }
}

struct GuardedJobExecutor {
    inner: Rc<SimpleJobExecutor>,
    clock: ActiveClock,
    max_active_wall: Duration,
    cancel: Arc<AtomicBool>,
    max_jobs: u64,
    enqueued_jobs: Cell<u64>,
    breach: RefCell<Option<String>>,
}

impl GuardedJobExecutor {
    fn check(&self) -> JsResult<()> {
        if let Some(msg) = self.breach.borrow().as_ref() {
            return Err(JsNativeError::error().with_message(msg.clone()).into());
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(JsNativeError::error()
                .with_message("CANCELLED: workflow execution cancelled")
                .into());
        }
        if self.clock.elapsed() > self.max_active_wall {
            return Err(JsNativeError::error()
                .with_message(format!(
                    "LIMIT_EXCEEDED: active wall-time limit ({:?}) exceeded",
                    self.max_active_wall
                ))
                .into());
        }
        Ok(())
    }
}

impl JobExecutor for GuardedJobExecutor {
    fn enqueue_job(self: Rc<Self>, job: Job, context: &mut Context) {
        if self.breach.borrow().is_some() {
            return;
        }
        if self.cancel.load(Ordering::Relaxed) {
            *self.breach.borrow_mut() = Some("CANCELLED: workflow execution cancelled".to_string());
            return;
        }
        if self.clock.elapsed() > self.max_active_wall {
            *self.breach.borrow_mut() = Some(format!(
                "LIMIT_EXCEEDED: active wall-time limit ({:?}) exceeded",
                self.max_active_wall
            ));
            return;
        }
        let next = self.enqueued_jobs.get().saturating_add(1);
        self.enqueued_jobs.set(next);
        if next > self.max_jobs {
            *self.breach.borrow_mut() = Some(format!(
                "LIMIT_EXCEEDED: microtask job limit ({}) exceeded",
                self.max_jobs
            ));
            return;
        }
        self.inner.clone().enqueue_job(job, context);
    }

    fn run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()> {
        self.check()?;
        self.inner.clone().run_jobs(context)?;
        self.check()?;
        Ok(())
    }
}

/// Hermetic embedded JS runner executing plain ES scripts and modules inside `boa_engine`.
#[derive(Debug, Clone)]
pub struct JsRunner {
    host: AgentHostClient,
    ask: Option<Arc<AskRuntime>>,
}

impl JsRunner {
    /// Creates a new [`JsRunner`] bound to `host` and optional `ask` oracle runtime.
    #[must_use]
    pub fn new(host: AgentHostClient, ask: Option<Arc<AskRuntime>>) -> Self {
        Self { host, ask }
    }

    /// Executes `source` inside a fresh hermetic `boa_engine` isolate.
    pub fn run(&self, source: &str, config: JsRunConfig) -> Result<JsRunOutput, JsRunError> {
        let cancel = config
            .cancel
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let clock = ActiveClock::start();
        let logs = Arc::new(Mutex::new(Vec::new()));

        let bridge = Arc::new(SessionBridge {
            host: self.host.clone(),
            ask: self.ask.clone(),
            clock: clock.clone(),
            max_active_wall: config.max_active_wall_time,
            cancel: Arc::clone(&cancel),
            logs: Arc::clone(&logs),
        });
        let guard = SessionBridgeGuard::insert(Arc::clone(&bridge));

        let loader = Rc::new(HermeticModuleLoader::new());
        let job_executor = Rc::new(GuardedJobExecutor {
            inner: Rc::new(SimpleJobExecutor::new()),
            clock: clock.clone(),
            max_active_wall: config.max_active_wall_time,
            cancel: Arc::clone(&cancel),
            max_jobs: config.max_loop_iterations.max(1024),
            enqueued_jobs: Cell::new(0),
            breach: RefCell::new(None),
        });

        let mut context = Context::builder()
            .module_loader(loader)
            .job_executor(Rc::clone(&job_executor))
            .build()
            .map_err(|err| {
                JsRunError::RuntimeError(format!("failed building JS context: {err}"))
            })?;

        context.insert_data(guard.session_id);
        {
            let limits = context.runtime_limits_mut();
            limits.set_loop_iteration_limit(config.max_loop_iterations);
            limits.set_recursion_limit(config.max_recursion_depth);
            limits.set_stack_size_limit(config.max_stack_size);
        }

        register_sandbox_globals(&mut context, config.input.as_ref())
            .map_err(|err| classify_js_error(err, &mut context))?;

        install_sdk_globals(&mut context).map_err(|err| classify_js_error(err, &mut context))?;
        job_executor.enqueued_jobs.set(0);

        let result_val =
            match Script::parse(Source::from_bytes(source.as_bytes()), None, &mut context) {
                Ok(script) => {
                    let val = script
                        .evaluate(&mut context)
                        .map_err(|err| classify_js_error(err, &mut context))?;
                    context
                        .run_jobs()
                        .map_err(|err| classify_js_error(err, &mut context))?;
                    resolve_maybe_promise(val, &mut context)?
                }
                Err(script_err) => {
                    // Fall back to ES module evaluation for `import`/`export`/top-level `await`.
                    if let Ok(module) =
                        Module::parse(Source::from_bytes(source.as_bytes()), None, &mut context)
                    {
                        eval_module_and_extract(&module, &mut context)?
                    } else {
                        return Err(JsRunError::CompileError(format_js_error(
                            script_err,
                            &mut context,
                        )));
                    }
                }
            };

        check_execution_guards(&bridge).map_err(|err| classify_js_error(err, &mut context))?;

        let json_val = result_val
            .to_json(&mut context)
            .map_err(|err| classify_js_error(err, &mut context))?
            .unwrap_or(Value::Null);

        let (oracle_calls_used, oracle_cost_usd) = self
            .ask
            .as_ref()
            .map_or((0, 0.0), |runtime| runtime.usage_snapshot());
        let captured_logs = logs.lock().map(|l| l.clone()).unwrap_or_default();

        Ok(JsRunOutput {
            value: json_val,
            logs: captured_logs,
            active_elapsed: clock.elapsed(),
            oracle_calls_used,
            oracle_cost_usd,
        })
    }
}

fn eval_module_and_extract(module: &Module, context: &mut Context) -> Result<JsValue, JsRunError> {
    let promise = module.load_link_evaluate(context);
    context
        .run_jobs()
        .map_err(|err| classify_js_error(err, context))?;
    match promise.state() {
        PromiseState::Fulfilled(_) => {
            let ns = module.namespace(context);
            if ns
                .has_own_property(js_string!("default"), context)
                .map_err(|err| classify_js_error(err, context))?
            {
                let val = ns
                    .get(js_string!("default"), context)
                    .map_err(|err| classify_js_error(err, context))?;
                return resolve_maybe_promise(val, context);
            }
            if ns
                .has_own_property(js_string!("result"), context)
                .map_err(|err| classify_js_error(err, context))?
            {
                let val = ns
                    .get(js_string!("result"), context)
                    .map_err(|err| classify_js_error(err, context))?;
                return resolve_maybe_promise(val, context);
            }
            let global_res = context
                .global_object()
                .get(js_string!("__mudResult"), context)
                .map_err(|err| classify_js_error(err, context))?;
            if !global_res.is_undefined() {
                return resolve_maybe_promise(global_res, context);
            }
            Ok(JsValue::undefined())
        }
        PromiseState::Rejected(err_val) => {
            Err(classify_js_error(JsError::from_opaque(err_val), context))
        }
        PromiseState::Pending => Err(JsRunError::RuntimeError(
            "module evaluation left unresolved pending promise".to_string(),
        )),
    }
}

fn resolve_maybe_promise(val: JsValue, context: &mut Context) -> Result<JsValue, JsRunError> {
    let Some(obj) = val.as_object() else {
        return Ok(val);
    };
    let Ok(promise) = JsPromise::from_object(obj.clone()) else {
        return Ok(val);
    };
    match promise.state() {
        PromiseState::Fulfilled(inner) => Ok(inner),
        PromiseState::Rejected(err_val) => {
            Err(classify_js_error(JsError::from_opaque(err_val), context))
        }
        PromiseState::Pending => Err(JsRunError::RuntimeError(
            "script returned unresolved pending promise".to_string(),
        )),
    }
}

fn format_js_error(err: JsError, context: &mut Context) -> String {
    if let Some(native) = err.as_native() {
        return native.to_string();
    }
    if let Some(val) = err.as_opaque() {
        let base = val
            .to_string(context)
            .map_or_else(|_| err.to_string(), |s| s.to_std_string_escaped());
        if let Some(obj) = val.as_object()
            && let Ok(code_val) = obj.get(js_string!("code"), context)
            && let Some(code_str) = code_val.as_string()
        {
            return format!("{base} [{}]", code_str.to_std_string_escaped());
        }
        return base;
    }
    err.to_string()
}

fn classify_js_error(err: JsError, context: &mut Context) -> JsRunError {
    let msg = format_js_error(err, context);
    if let Some(rest) = msg.strip_prefix("Error: CANCELLED: ") {
        return JsRunError::Cancelled(rest.to_string());
    }
    if msg.contains("CANCELLED:") {
        return JsRunError::Cancelled(msg);
    }
    if msg.contains("LIMIT_EXCEEDED:")
        || msg.contains("Maximum loop iteration limit")
        || msg.contains("Maximum recursion limit")
        || msg.contains("Maximum call stack size exceeded")
        || msg.contains("RuntimeLimit")
    {
        return JsRunError::LimitExceeded(msg);
    }
    if msg.contains("BUDGET_EXCEEDED:") {
        return JsRunError::Ask(AskError::BudgetExceeded(msg));
    }
    if msg.contains("SCHEMA_VALIDATION_FAILED:") {
        return JsRunError::Ask(AskError::SchemaValidation(msg));
    }
    if msg.contains("HostRpcError:")
        || msg.contains("CAPABILITY_DENIED:")
        || msg.contains("INVALID_ARGUMENT:")
        || msg.contains("NOT_FOUND:")
        || msg.contains("CONFLICT:")
    {
        return JsRunError::HostRpc(msg);
    }
    JsRunError::RuntimeError(msg)
}

fn register_sandbox_globals(context: &mut Context, input: Option<&Value>) -> JsResult<()> {
    let host_call = NativeFunction::from_copy_closure(|_this, args, context| {
        let bridge = current_bridge(context)?;
        check_execution_guards(&bridge)?;

        let method = args
            .first()
            .and_then(JsValue::as_string)
            .map(|s| s.to_std_string_escaped())
            .ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("__mudHostCall(method, params): method must be a string")
            })?;

        let params = match args.get(1) {
            None => Value::Object(serde_json::Map::new()),
            Some(v) if v.is_undefined() || v.is_null() => Value::Object(serde_json::Map::new()),
            Some(v) => v.to_json(context)?.unwrap_or(Value::Null),
        };

        let envelope = match bridge.host.call_raw(&method, params) {
            Ok(result) => serde_json::json!({
                "__mud_rpc_envelope": true,
                "ok": true,
                "result": result,
            }),
            Err(HostRpcError {
                code,
                message,
                details,
            }) => serde_json::json!({
                "__mud_rpc_envelope": true,
                "ok": false,
                "error": {
                    "code": code.as_str(),
                    "message": message,
                    "details": details,
                }
            }),
        };

        JsValue::from_json(&envelope, context)
    });

    context.register_global_callable(js_string!("__mudHostCall"), 2, host_call)?;

    let ask_fn = NativeFunction::from_copy_closure(|_this, args, context| {
        let bridge = current_bridge(context)?;
        check_execution_guards(&bridge)?;

        let Some(ask_runtime) = &bridge.ask else {
            let envelope = serde_json::json!({
                "ok": false,
                "abstained": true,
                "value": Value::Null,
                "reason": "ask runtime is not configured",
                "cached": false,
                "cost_usd": 0.0,
                "cache_key": "",
            });
            return JsValue::from_json(&envelope, context);
        };

        let req_val = args
            .first()
            .ok_or_else(|| {
                JsNativeError::typ().with_message("ask(req): request object is required")
            })?
            .to_json(context)?
            .unwrap_or(Value::Null);

        let req: AskRequest = serde_json::from_value(req_val).map_err(|err| {
            JsNativeError::typ().with_message(format!("ask(req): invalid request payload: {err}"))
        })?;

        let outcome = ask_runtime
            .ask(&req, &bridge.clock)
            .map_err(|err| JsNativeError::error().with_message(err.to_string()))?;
        check_execution_guards(&bridge)?;

        JsValue::from_json(&outcome.to_js_envelope(), context)
    });

    context.register_global_callable(js_string!("ask"), 1, ask_fn)?;

    let log_fn = NativeFunction::from_copy_closure(|_this, args, context| {
        let bridge = current_bridge(context)?;
        check_execution_guards(&bridge)?;
        let mut parts = Vec::with_capacity(args.len());
        for arg in args {
            parts.push(arg.to_string(context)?.to_std_string_escaped());
        }
        if let Ok(mut logs) = bridge.logs.lock()
            && logs.len() < 1024
        {
            logs.push(parts.join(" "));
        }
        Ok(JsValue::undefined())
    });

    let console_obj = JsObject::with_object_proto(context.intrinsics());
    let log_js = log_fn.to_js_function(context.realm());
    console_obj.set(js_string!("log"), log_js.clone(), false, context)?;
    console_obj.set(js_string!("info"), log_js.clone(), false, context)?;
    console_obj.set(js_string!("warn"), log_js.clone(), false, context)?;
    console_obj.set(js_string!("error"), log_js, false, context)?;
    context.register_global_property(js_string!("console"), console_obj, Attribute::all())?;

    let input_val = match input {
        Some(v) => JsValue::from_json(v, context)?,
        None => JsValue::from(JsObject::with_object_proto(context.intrinsics())),
    };
    context.register_global_property(
        js_string!("__mudWorkflowInput"),
        input_val,
        Attribute::all(),
    )?;

    Ok(())
}

fn install_sdk_globals(context: &mut Context) -> JsResult<()> {
    let bootstrap_src = r#"
import * as mudNs from "./mud.js";
import * as imgNs from "./img.js";
globalThis.mud = mudNs;
globalThis.img = imgNs;
globalThis.proposals = mudNs.proposals;
globalThis.edit = mudNs.edit;
globalThis.HostRpcError = mudNs.HostRpcError;
"#;
    let module = Module::parse(Source::from_bytes(bootstrap_src.as_bytes()), None, context)?;
    let promise = module.load_link_evaluate(context);
    context.run_jobs()?;
    match promise.state() {
        PromiseState::Fulfilled(_) => Ok(()),
        PromiseState::Rejected(err) => Err(JsError::from_opaque(err)),
        PromiseState::Pending => Err(JsNativeError::error()
            .with_message("SDK bootstrap module remained pending")
            .into()),
    }
}
