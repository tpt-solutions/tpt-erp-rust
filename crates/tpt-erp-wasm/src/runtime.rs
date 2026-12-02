//! The plugin runtime: engine configuration, module loading, execution, and hot-swap.
//!
//! Two types live here:
//!
//! - [`PluginRuntime`] — owns the shared wasmi [`Engine`] and a [`Linker`] that provides
//!   the `erp::call` host import. Cheap to create and share across threads.
//! - [`PluginHandle`] — a loaded plugin: its compiled module, host context and tenant.
//!   Supports [`PluginHandle::swap_module`] for hot-swapping the code.
//!
//! Every `run` call gets a fresh store and a fresh instance, so guest state never survives
//! a call and each call starts with its own fuel and memory budget.

use std::sync::Arc;

use wasmi::{
    Caller, Config, Engine, Extern, ExternType, Instance, Linker, Memory, Module, ResourceLimiter,
    Store, StoreLimitsBuilder, TrapCode, TypedFunc, ValType,
    errors::{ErrorKind, InstantiationError, MemoryError},
};

use tpt_erp_tenant::TenantId;

use crate::host::{HostContext, MAX_HOST_MESSAGE_BYTES, TptHost};

/// Import module and field the guest must use for host reads.
pub const ERP_IMPORT_MODULE: &str = "erp";
/// Name of the single host import: `erp::call(req_ptr: i32, req_len: i32) -> i64`.
pub const ERP_IMPORT_CALL: &str = "call";

/// Size of the response envelope header: one tag byte plus a little-endian `u32` length.
const ENVELOPE_HEADER_BYTES: usize = 5;

/// Configuration for the sandbox: resource ceilings applied per plugin.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Maximum WebAssembly instructions (fuel) per `run` call.
    ///
    /// Fuel is the CPU barrier: it counts executed operations, so a runaway loop is cut
    /// off deterministically. Default 100 million. There is no wall-clock watchdog —
    /// wasmi cannot preempt a running guest, so fuel is the only interruption mechanism.
    pub fuel_per_call: u64,
    /// Hard memory ceiling in bytes for a single plugin instance. Default 32 MiB.
    pub max_memory_bytes: usize,
    /// Optional hard cap on the module size in bytes, checked *before* compilation.
    pub max_module_bytes: Option<usize>,
    /// Maximum number of core instances a guest may create per call.
    pub max_instances: usize,
    /// Maximum total number of table elements a guest may create per call.
    pub max_table_elements: usize,
    /// Maximum size in bytes of the `input` passed to `run`, and of the output it returns.
    pub max_io_bytes: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            fuel_per_call: 100_000_000,
            max_memory_bytes: 32 * 1024 * 1024,
            max_module_bytes: Some(8 * 1024 * 1024),
            max_instances: 16,
            max_table_elements: 10_000,
            max_io_bytes: 1024 * 1024,
        }
    }
}

/// Refuse a payload larger than `limit`. Shared by the input and output checks so both
/// report the same error shape.
fn check_payload(what: &'static str, actual: usize, limit: usize) -> Result<(), RuntimeError> {
    if actual > limit {
        Err(RuntimeError::PayloadTooLarge {
            what,
            actual,
            limit,
        })
    } else {
        Ok(())
    }
}

/// Errors raised while loading, instantiating, or running a plugin.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// The module does not satisfy the plugin ABI (unsupported imports, missing or
    /// mistyped exports, or it does not compile).
    #[error("invalid plugin: {0}")]
    InvalidPlugin(String),
    /// The guest exceeded its fuel or memory budget.
    #[error("plugin exceeded its resource budget")]
    ResourceExhausted,
    /// The guest's `run` returned an application error string.
    #[error("plugin run failed: {0}")]
    PluginError(String),
    /// The runtime could not be set up.
    #[error("runtime setup failed: {0}")]
    Setup(String),
    /// An `input` or `output` payload exceeded `RuntimeConfig::max_io_bytes`.
    #[error("{what} is {actual} bytes, exceeding the {limit} byte limit")]
    PayloadTooLarge {
        what: &'static str,
        actual: usize,
        limit: usize,
    },
}

/// Shared runtime: engine + linker. Create once, load many plugins.
pub struct PluginRuntime {
    engine: Engine,
    linker: Arc<Linker<TptHost>>,
    config: RuntimeConfig,
}

/// Cheap-to-clone handles to the shared engine, linker and config, held by each
/// [`PluginHandle`].
#[derive(Clone)]
struct RuntimeRef {
    engine: Engine,
    linker: Arc<Linker<TptHost>>,
    config: RuntimeConfig,
}

impl PluginRuntime {
    /// Build a runtime with the given sandbox configuration.
    pub fn new(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        let mut cfg = Config::default();
        // Fuel is the CPU barrier for every guest call.
        cfg.consume_fuel(true);
        let engine = Engine::new(&cfg);

        let mut linker: Linker<TptHost> = Linker::new(&engine);
        // The only host import. No WASI is linked, which keeps plugins computation-only.
        linker
            .func_wrap(
                ERP_IMPORT_MODULE,
                ERP_IMPORT_CALL,
                |mut caller: Caller<'_, TptHost>,
                 ptr: i32,
                 len: i32|
                 -> Result<i64, wasmi::Error> { host_call(&mut caller, ptr, len) },
            )
            .map_err(|e| RuntimeError::Setup(format!("failed to link erp::call: {e}")))?;

        Ok(Self {
            engine,
            linker: Arc::new(linker),
            config,
        })
    }

    fn handle_ref(&self) -> RuntimeRef {
        RuntimeRef {
            engine: self.engine.clone(),
            linker: Arc::clone(&self.linker),
            config: self.config.clone(),
        }
    }

    /// Load a plugin from core Wasm module bytes (binary or text format).
    ///
    /// `name` is an operator-facing label used in errors/logs. `tenant` identifies the tenant
    /// the plugin runs for, which scopes its host data. `ctx` is the host read-model the plugin
    /// will query through `erp`.
    pub fn load(
        &self,
        name: &str,
        tenant: TenantId,
        wasm: &[u8],
        ctx: Box<dyn HostContext>,
    ) -> Result<PluginHandle, RuntimeError> {
        let module = compile_module(&self.engine, &self.config, wasm)?;
        Ok(PluginHandle {
            name: name.to_string(),
            tenant,
            runtime: self.handle_ref(),
            module: Arc::new(module),
            ctx: Arc::from(ctx),
            last_fuel_used: 0,
        })
    }
}

/// Compile a module and check it against the plugin ABI before it can run.
fn compile_module(
    engine: &Engine,
    config: &RuntimeConfig,
    wasm: &[u8],
) -> Result<Module, RuntimeError> {
    if let Some(cap) = config.max_module_bytes
        && wasm.len() > cap
    {
        return Err(RuntimeError::InvalidPlugin(format!(
            "module is {} bytes, exceeding the {} byte limit",
            wasm.len(),
            cap
        )));
    }
    let module = Module::new(engine, wasm)
        .map_err(|e| RuntimeError::InvalidPlugin(format!("failed to compile module: {e}")))?;
    check_abi(&module)?;
    Ok(module)
}

/// Verify that a module imports only `erp::call` with the expected signature, and exports
/// `memory`, `alloc` and `run` with the expected types.
fn check_abi(module: &Module) -> Result<(), RuntimeError> {
    for import in module.imports() {
        if import.module() != ERP_IMPORT_MODULE || import.name() != ERP_IMPORT_CALL {
            return Err(RuntimeError::InvalidPlugin(format!(
                "unsupported import `{}::{}`: plugins may import only `{}::{}`",
                import.module(),
                import.name(),
                ERP_IMPORT_MODULE,
                ERP_IMPORT_CALL
            )));
        }
        match import.ty() {
            ExternType::Func(ty)
                if ty.params() == [ValType::I32, ValType::I32]
                    && ty.results() == [ValType::I64] => {}
            _ => {
                return Err(RuntimeError::InvalidPlugin(
                    "`erp::call` must have type (i32, i32) -> i64".into(),
                ));
            }
        }
    }
    match module.get_export("memory") {
        Some(ExternType::Memory(_)) => {}
        _ => {
            return Err(RuntimeError::InvalidPlugin(
                "missing exported `memory`".into(),
            ));
        }
    }
    expect_func(module, "alloc", &[ValType::I32], &[ValType::I32])?;
    expect_func(
        module,
        "run",
        &[ValType::I32, ValType::I32],
        &[ValType::I32],
    )?;
    Ok(())
}

fn expect_func(
    module: &Module,
    name: &str,
    params: &[ValType],
    results: &[ValType],
) -> Result<(), RuntimeError> {
    match module.get_export(name) {
        Some(ExternType::Func(ty)) if ty.params() == params && ty.results() == results => Ok(()),
        Some(_) => Err(RuntimeError::InvalidPlugin(format!(
            "export `{name}` has the wrong signature"
        ))),
        None => Err(RuntimeError::InvalidPlugin(format!(
            "missing export `{name}`"
        ))),
    }
}

/// A fresh store for one call: fuel and memory/instance limits applied, host state bound.
fn new_store(
    engine: &Engine,
    config: &RuntimeConfig,
    ctx: Arc<dyn HostContext>,
) -> Result<Store<TptHost>, RuntimeError> {
    let limits = StoreLimitsBuilder::new()
        .memory_size(config.max_memory_bytes)
        .instances(config.max_instances)
        .table_elements(config.max_table_elements)
        .build();
    let mut store = Store::new(engine, TptHost::new(ctx, limits));
    store
        .set_fuel(config.fuel_per_call)
        .map_err(|e| RuntimeError::Setup(format!("failed to set fuel: {e}")))?;
    store.limiter(|state: &mut TptHost| -> &mut dyn ResourceLimiter { &mut state.limits });
    Ok(store)
}

/// Serve `erp::call`: read the request from guest memory, answer it from the host context,
/// ask the guest to allocate room for the response, write it there, and return its
/// location packed as `(ptr << 32) | len`.
fn host_call(caller: &mut Caller<'_, TptHost>, ptr: i32, len: i32) -> Result<i64, wasmi::Error> {
    let memory = guest_memory(caller)?;
    let len = len as u32 as usize;
    if len > MAX_HOST_MESSAGE_BYTES {
        return Err(wasmi::Error::new("erp::call request is too large"));
    }
    let mut request = vec![0u8; len];
    memory.read(&*caller, ptr as u32 as usize, &mut request)?;

    let response = caller.data().handle_request(&request);

    let alloc = match caller.get_export("alloc") {
        Some(Extern::Func(f)) => f.typed::<i32, i32>(&*caller)?,
        _ => return Err(wasmi::Error::new("guest exports no `alloc`")),
    };
    let out_len = response.len();
    let out_ptr = alloc.call(&mut *caller, out_len as i32)? as u32 as usize;
    memory.write(&mut *caller, out_ptr, &response)?;

    Ok((((out_ptr as u64) << 32) | out_len as u64) as i64)
}

fn guest_memory(caller: &Caller<'_, TptHost>) -> Result<Memory, wasmi::Error> {
    match caller.get_export("memory") {
        Some(Extern::Memory(m)) => Ok(m),
        _ => Err(wasmi::Error::new("guest exports no `memory`")),
    }
}

/// A loaded plugin.
///
/// Calls take `&mut self`, so one handle serves one caller at a time; use one handle per
/// concurrent caller if true parallelism is required.
pub struct PluginHandle {
    name: String,
    /// The tenant this plugin runs for (its isolation context).
    tenant: TenantId,
    runtime: RuntimeRef,
    module: Arc<Module>,
    ctx: Arc<dyn HostContext>,
    /// Fuel the most recent `run` consumed, set on every path including traps.
    last_fuel_used: u64,
}

impl PluginHandle {
    /// Operator-facing plugin name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The tenant this plugin runs for.
    pub fn tenant(&self) -> TenantId {
        self.tenant
    }

    /// Fuel consumed by the most recent `run` call, or 0 before the first call. Reported on
    /// every path, including traps, so a failing call still shows what it spent.
    pub fn last_fuel_used(&self) -> u64 {
        self.last_fuel_used
    }

    /// Replace the running code with a freshly compiled module, preserving the plugin name,
    /// tenant and host context. The next call uses the new code; no host restart required.
    pub fn swap_module(&mut self, wasm: &[u8]) -> Result<(), RuntimeError> {
        let module = compile_module(&self.runtime.engine, &self.runtime.config, wasm)?;
        self.module = Arc::new(module);
        Ok(())
    }

    /// Invoke the plugin's `run` with a JSON `input` string and return its JSON output.
    ///
    /// Fuel is set fresh for every call, so the budget is per call, not per handle lifetime.
    /// A budget overrun surfaces as [`RuntimeError::ResourceExhausted`]. The fuel consumed is
    /// recorded in [`PluginHandle::last_fuel_used`] on every path, including traps.
    pub fn run(&mut self, input: &str) -> Result<String, RuntimeError> {
        check_payload("input", input.len(), self.runtime.config.max_io_bytes)?;
        let fuel_budget = self.runtime.config.fuel_per_call;
        let mut store = new_store(
            &self.runtime.engine,
            &self.runtime.config,
            Arc::clone(&self.ctx),
        )?;

        let outcome = invoke(
            &mut store,
            &self.runtime.linker,
            &self.module,
            input,
            self.runtime.config.max_io_bytes,
        );

        let fuel_remaining = store.get_fuel().unwrap_or(0);
        let consumed = fuel_budget.saturating_sub(fuel_remaining);
        self.last_fuel_used = consumed;

        match outcome? {
            Ok(output) => Ok(output),
            Err(message) => Err(RuntimeError::PluginError(message)),
        }
    }
}

/// Instantiate the module in `store`, call `run` on `input`, and decode the response
/// envelope. The outer `Result` is a host-side failure; the inner one is the guest's own
/// `Ok` or `Err` answer.
fn invoke(
    store: &mut Store<TptHost>,
    linker: &Linker<TptHost>,
    module: &Module,
    input: &str,
    max_io_bytes: usize,
) -> Result<Result<String, String>, RuntimeError> {
    let instance: Instance = linker
        .instantiate_and_start(&mut *store, module)
        .map_err(map_trap)?;
    let memory = match instance.get_export(&*store, "memory") {
        Some(Extern::Memory(m)) => m,
        _ => {
            return Err(RuntimeError::InvalidPlugin(
                "missing exported `memory`".into(),
            ));
        }
    };
    let alloc: TypedFunc<i32, i32> = typed_export(&instance, store, "alloc")?;
    let run: TypedFunc<(i32, i32), i32> = typed_export(&instance, store, "run")?;

    let input_len = input.len();
    let input_ptr = alloc
        .call(&mut *store, input_len as i32)
        .map_err(map_trap)? as u32 as usize;
    memory
        .write(&mut *store, input_ptr, input.as_bytes())
        .map_err(map_trap)?;

    let envelope = run
        .call(&mut *store, (input_ptr as i32, input_len as i32))
        .map_err(map_trap)? as u32 as usize;

    let mut header = [0u8; ENVELOPE_HEADER_BYTES];
    memory
        .read(&*store, envelope, &mut header)
        .map_err(map_trap)?;
    let tag = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    check_payload("output", len, max_io_bytes)?;

    let mut payload = vec![0u8; len];
    memory
        .read(&*store, envelope + ENVELOPE_HEADER_BYTES, &mut payload)
        .map_err(map_trap)?;
    let text = String::from_utf8(payload)
        .map_err(|_| RuntimeError::InvalidPlugin("run returned non-UTF-8 output".into()))?;

    match tag {
        0 => Ok(Ok(text)),
        1 => Ok(Err(text)),
        other => Err(RuntimeError::InvalidPlugin(format!(
            "run returned unknown envelope tag {other}"
        ))),
    }
}

fn typed_export<P, R>(
    instance: &Instance,
    store: &Store<TptHost>,
    name: &str,
) -> Result<TypedFunc<P, R>, RuntimeError>
where
    P: wasmi::WasmParams,
    R: wasmi::WasmResults,
{
    match instance.get_export(store, name) {
        Some(Extern::Func(f)) => f
            .typed::<P, R>(store)
            .map_err(|e| RuntimeError::InvalidPlugin(format!("export `{name}`: {e}"))),
        _ => Err(RuntimeError::InvalidPlugin(format!(
            "missing export `{name}`"
        ))),
    }
}

/// Translate a wasmi error into the runtime's error type. Fuel exhaustion is a resource
/// budget failure, and so is a limiter denial (a memory or table growth the `StoreLimits`
/// refused). Every other trap is a fault in the plugin. All matches are on typed error
/// kinds, never on message text.
fn map_trap(e: impl Into<wasmi::Error>) -> RuntimeError {
    let e: wasmi::Error = e.into();
    let limiter_denied = matches!(
        e.kind(),
        ErrorKind::Memory(MemoryError::ResourceLimiterDeniedAllocation)
            | ErrorKind::Memory(MemoryError::OutOfSystemMemory)
            | ErrorKind::Instantiation(InstantiationError::FailedToInstantiateMemory(
                MemoryError::ResourceLimiterDeniedAllocation | MemoryError::OutOfSystemMemory
            ))
    );
    if limiter_denied {
        return RuntimeError::ResourceExhausted;
    }
    match e.as_trap_code() {
        // wasmi reports a denied growth on some executor paths with this trap code.
        Some(TrapCode::OutOfFuel | TrapCode::GrowthOperationLimited) => {
            RuntimeError::ResourceExhausted
        }
        _ => RuntimeError::InvalidPlugin(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Money;

    #[derive(Clone)]
    struct Ctx;

    impl HostContext for Ctx {
        fn account_balance(&self, _account: &str) -> Option<Money> {
            None
        }
        fn stock_level(&self, _sku: &str) -> Option<u64> {
            None
        }
        fn current_tenant(&self) -> String {
            String::new()
        }
        fn clone_box(&self) -> Box<dyn HostContext> {
            Box::new(self.clone())
        }
    }

    fn runtime() -> PluginRuntime {
        PluginRuntime::new(RuntimeConfig::default()).unwrap()
    }

    fn load(rt: &PluginRuntime, wat: &str) -> Result<PluginHandle, RuntimeError> {
        rt.load("test", TenantId::new(), wat.as_bytes(), Box::new(Ctx))
    }

    /// A module whose `run` returns the envelope stored at offset 2048.
    fn envelope_module(envelope: &str) -> String {
        format!(
            r#"(module
                (memory (export "memory") 1)
                (func (export "alloc") (param i32) (result i32) (i32.const 1024))
                (data (i32.const 2048) "{envelope}")
                (func (export "run") (param i32 i32) (result i32) (i32.const 2048)))"#
        )
    }

    #[test]
    fn payloads_at_the_limit_pass_and_larger_ones_are_refused() {
        assert!(check_payload("input", 10, 10).is_ok());
        match check_payload("output", 11, 10) {
            Err(RuntimeError::PayloadTooLarge {
                what,
                actual,
                limit,
            }) => {
                assert_eq!(what, "output");
                assert_eq!(actual, 11);
                assert_eq!(limit, 10);
            }
            other => panic!("expected PayloadTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn defaults_bound_instances_tables_and_payloads() {
        let cfg = RuntimeConfig::default();
        assert!(cfg.max_instances > 0 && cfg.max_table_elements > 0);
        assert!(cfg.max_io_bytes >= 1024);
    }

    #[test]
    fn module_importing_wasi_is_rejected() {
        let wat = r#"(module
            (import "wasi_snapshot_preview1" "fd_write"
                (func (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "alloc") (param i32) (result i32) (i32.const 0))
            (func (export "run") (param i32 i32) (result i32) (i32.const 0)))"#;
        match load(&runtime(), wat) {
            Err(RuntimeError::InvalidPlugin(msg)) => {
                assert!(msg.contains("wasi_snapshot_preview1"))
            }
            other => panic!("expected InvalidPlugin, got {:?}", other.err()),
        }
    }

    #[test]
    fn module_without_run_export_is_rejected() {
        let wat = r#"(module
            (memory (export "memory") 1)
            (func (export "alloc") (param i32) (result i32) (i32.const 0)))"#;
        assert!(matches!(
            load(&runtime(), wat),
            Err(RuntimeError::InvalidPlugin(_))
        ));
    }

    #[test]
    fn run_with_the_wrong_signature_is_rejected() {
        let wat = r#"(module
            (memory (export "memory") 1)
            (func (export "alloc") (param i32) (result i32) (i32.const 0))
            (func (export "run") (result i64) (i64.const 0)))"#;
        assert!(matches!(
            load(&runtime(), wat),
            Err(RuntimeError::InvalidPlugin(_))
        ));
    }

    #[test]
    fn success_envelope_becomes_the_output() {
        // tag 0, length 5 (little endian), payload "hello"
        let mut handle = load(&runtime(), &envelope_module(r"\00\05\00\00\00hello")).unwrap();
        assert_eq!(handle.run("{}").unwrap(), "hello");
    }

    #[test]
    fn error_envelope_becomes_a_plugin_error() {
        let mut handle = load(&runtime(), &envelope_module(r"\01\04\00\00\00boom")).unwrap();
        match handle.run("{}") {
            Err(RuntimeError::PluginError(msg)) => assert_eq!(msg, "boom"),
            other => panic!("expected PluginError, got {other:?}"),
        }
    }

    #[test]
    fn declared_memory_over_the_limit_is_resource_exhausted() {
        // 2000 pages = 125 MiB, far above the 32 MiB default, so the limiter refuses the
        // instance at instantiation time.
        let wat = r#"(module
            (memory (export "memory") 2000)
            (func (export "alloc") (param i32) (result i32) (i32.const 0))
            (func (export "run") (param i32 i32) (result i32) (i32.const 0)))"#;
        let rt = runtime();
        let mut handle = load(&rt, wat).unwrap();
        let got = handle.run("{}");
        assert!(
            matches!(got, Err(RuntimeError::ResourceExhausted)),
            "got {got:?}"
        );
    }

    #[test]
    fn guest_growth_past_the_limit_is_denied_not_granted() {
        // Growing past the limit must fail the `memory.grow` instruction (-1, per the wasm
        // spec) rather than succeed. The guest sees the -1 and reports it in its envelope.
        let wat = r#"(module
            (memory (export "memory") 1)
            (data (i32.const 2048) "\00\06\00\00\00denied")
            (data (i32.const 4096) "\00\05\00\00\00grant")
            (func (export "alloc") (param i32) (result i32) (i32.const 0))
            (func (export "run") (param i32 i32) (result i32)
                (if (result i32) (i32.eq (memory.grow (i32.const 2000)) (i32.const -1))
                    (then (i32.const 2048))
                    (else (i32.const 4096)))))"#;
        let rt = runtime();
        let mut handle = load(&rt, wat).unwrap();
        assert_eq!(handle.run("{}").unwrap(), "denied");
    }

    #[test]
    fn runaway_loop_exhausts_fuel() {
        let wat = r#"(module
            (memory (export "memory") 1)
            (func (export "alloc") (param i32) (result i32) (i32.const 0))
            (func (export "run") (param i32 i32) (result i32)
                (loop $spin (br $spin))
                (i32.const 0)))"#;
        let rt = PluginRuntime::new(RuntimeConfig {
            fuel_per_call: 50_000,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let mut handle = load(&rt, wat).unwrap();
        assert!(matches!(
            handle.run("{}"),
            Err(RuntimeError::ResourceExhausted)
        ));
    }

    #[test]
    fn oversized_input_is_refused_before_the_guest_runs() {
        let rt = PluginRuntime::new(RuntimeConfig {
            max_io_bytes: 4,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let mut handle = load(&rt, &envelope_module(r"\00\00\00\00\00")).unwrap();
        assert!(matches!(
            handle.run("too long"),
            Err(RuntimeError::PayloadTooLarge { what: "input", .. })
        ));
    }

    #[test]
    fn swap_replaces_the_module_in_place() {
        let rt = runtime();
        let mut handle = load(&rt, &envelope_module(r"\00\01\00\00\00a")).unwrap();
        assert_eq!(handle.run("{}").unwrap(), "a");
        handle
            .swap_module(envelope_module(r"\00\01\00\00\00b").as_bytes())
            .unwrap();
        assert_eq!(handle.run("{}").unwrap(), "b");
        assert_eq!(handle.name(), "test");
    }
}
