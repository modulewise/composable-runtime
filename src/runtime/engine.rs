//! The wasmtime engine and the component lifecycle: each component's linker is
//! built from the capabilities its spec grants, then the component is
//! instantiated, or invoked once.

use anyhow::Result;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use wasmtime::{
    Cache, Config, Engine, ResourceLimiter, Store,
    component::{Component as WasmComponent, InstancePre, Linker},
};
use wasmtime_wasi::cli::{WasiCli, WasiCliView};
use wasmtime_wasi::clocks::{WasiClocks, WasiClocksView};
use wasmtime_wasi::filesystem::{WasiFilesystem, WasiFilesystemView};
use wasmtime_wasi::random::{WasiRandom, WasiRandomView};
use wasmtime_wasi::sockets::{WasiSockets, WasiSocketsView};
use wasmtime_wasi::{FsPerms, ResourceTable, WasiCtxBuilder};
use wasmtime_wasi_http::WasiHttpCtx;

use crate::component::ComponentInstance;
use crate::composition::registry::{
    CapabilityRegistry, ComponentSpec, WasiVersion, split_wasi_kind,
};
use crate::types::{ComponentError, ComponentState, Function, HttpHooks, MemoryLimiter, Val};

/// The total size an instance's linear memories may grow to.
const INSTANCE_MEMORY_LIMIT: usize = 1 << 30;

/// The host allocation allowed per lift from a guest, of the arguments for its
/// calls into the host or its results for calls made by the host. wasmtime
/// charges the size of a `Val` (48 bytes) per element, so a byte list costs 48
/// times its length.
const HOSTCALL_FUEL: usize = 512 << 20;

/// Owns the wasmtime `Engine`, builds each component's `Linker` from the
/// capabilities its spec grants, and covers the component lifecycle:
/// `instantiate`, then `invoke` built on top of it.
#[derive(Clone)]
pub(crate) struct ComponentEngine {
    engine: Engine,
}

impl ComponentEngine {
    pub fn new() -> Result<Self> {
        let mut config = Config::new();
        config.cache(Some(Cache::from_file(None)?));
        config.parallel_compilation(true);
        config.wasm_component_model_async(true);
        // Synchronous stream.read/future.read builtins.
        config.wasm_component_model_more_async_builtins(true);
        // Stackful async lift, so an async call can block on those reads.
        config.wasm_component_model_async_stackful(true);
        // Cooperative threads.
        config.wasm_component_model_threading(true);
        config.wasm_component_model_fixed_length_lists(true);
        config.wasm_component_model_map(true);
        // Named imports and exports: `name: namespace:package/interface`.
        config.wasm_component_model_implements(true);
        config.memory_init_cow(true);
        config.wasm_gc(true);
        config.wasm_exceptions(true);
        config.wasm_function_references(true);
        let engine = Engine::new(&config)?;
        Ok(Self { engine })
    }

    fn create_linker(
        &self,
        capabilities: &[String],
        capability_registry: &CapabilityRegistry,
    ) -> Result<Linker<ComponentState>> {
        let mut linker = Linker::new(&self.engine);

        // Multiple capabilities may provide the same interface
        linker.allow_shadowing(true);

        // Add WASI interfaces based on explicitly requested capabilities
        for capability_name in capabilities {
            if let Some(capability) = capability_registry.get_capability(capability_name) {
                if capability.kind.starts_with("wasi:") {
                    use wasmtime_wasi::p2::bindings::{cli, clocks, filesystem, random, sockets};

                    // `wasi:p2` is a bundle alias (hardcoded version), so it
                    // is matched exactly rather than through split_wasi_kind.
                    if capability.kind == "wasi:p2" {
                        wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
                        continue;
                    }

                    match split_wasi_kind(&capability.kind) {
                        ("wasi:cli", WasiVersion::P3) => {
                            wasmtime_wasi::p3::cli::add_to_linker(&mut linker)?;
                        }
                        ("wasi:cli", WasiVersion::P2) => {
                            cli::stdin::add_to_linker::<ComponentState, WasiCli>(
                                &mut linker,
                                ComponentState::cli,
                            )?;
                            cli::stdout::add_to_linker::<ComponentState, WasiCli>(
                                &mut linker,
                                ComponentState::cli,
                            )?;
                            cli::stderr::add_to_linker::<ComponentState, WasiCli>(
                                &mut linker,
                                ComponentState::cli,
                            )?;
                            cli::environment::add_to_linker::<ComponentState, WasiCli>(
                                &mut linker,
                                ComponentState::cli,
                            )?;
                        }
                        ("wasi:clocks", WasiVersion::P3) => {
                            wasmtime_wasi::p3::clocks::add_to_linker(&mut linker)?;
                        }
                        ("wasi:clocks", WasiVersion::P2) => {
                            clocks::wall_clock::add_to_linker::<ComponentState, WasiClocks>(
                                &mut linker,
                                ComponentState::clocks,
                            )?;
                            clocks::monotonic_clock::add_to_linker::<ComponentState, WasiClocks>(
                                &mut linker,
                                ComponentState::clocks,
                            )?;
                        }
                        ("wasi:filesystem", WasiVersion::P3) => {
                            wasmtime_wasi::p3::filesystem::add_to_linker(&mut linker)?;
                        }
                        ("wasi:filesystem", WasiVersion::P2) => {
                            filesystem::types::add_to_linker::<ComponentState, WasiFilesystem>(
                                &mut linker,
                                ComponentState::filesystem,
                            )?;
                            filesystem::preopens::add_to_linker::<ComponentState, WasiFilesystem>(
                                &mut linker,
                                ComponentState::filesystem,
                            )?;
                            wasmtime_wasi_io::add_to_linker_async(&mut linker)?;
                        }
                        ("wasi:http", WasiVersion::P3) => {
                            wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;
                        }
                        ("wasi:http", WasiVersion::P2) => {
                            wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker)?;
                            wasmtime_wasi_io::add_to_linker_async(&mut linker)?;
                        }
                        ("wasi:io", WasiVersion::P2) => {
                            wasmtime_wasi_io::add_to_linker_async(&mut linker)?;
                        }
                        ("wasi:random", WasiVersion::P3) => {
                            wasmtime_wasi::p3::random::add_to_linker(&mut linker)?;
                        }
                        ("wasi:random", WasiVersion::P2) => {
                            random::random::add_to_linker::<ComponentState, WasiRandom>(
                                &mut linker,
                                |state| <ComponentState as WasiRandomView>::random(state),
                            )?;
                            random::insecure::add_to_linker::<ComponentState, WasiRandom>(
                                &mut linker,
                                |state| <ComponentState as WasiRandomView>::random(state),
                            )?;
                            random::insecure_seed::add_to_linker::<ComponentState, WasiRandom>(
                                &mut linker,
                                |state| <ComponentState as WasiRandomView>::random(state),
                            )?;
                        }
                        ("wasi:sockets", WasiVersion::P3) => {
                            wasmtime_wasi::p3::sockets::add_to_linker(&mut linker)?;
                        }
                        ("wasi:sockets", WasiVersion::P2) => {
                            sockets::tcp::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                ComponentState::sockets,
                            )?;
                            sockets::udp::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                ComponentState::sockets,
                            )?;
                            sockets::network::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                &Default::default(),
                                ComponentState::sockets,
                            )?;
                            sockets::instance_network::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                ComponentState::sockets,
                            )?;
                            sockets::ip_name_lookup::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                ComponentState::sockets,
                            )?;
                            sockets::tcp_create_socket::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                ComponentState::sockets,
                            )?;
                            sockets::udp_create_socket::add_to_linker::<ComponentState, WasiSockets>(
                                &mut linker,
                                ComponentState::sockets,
                            )?;
                        }
                        _ => {
                            anyhow::bail!("Unknown capability type: '{}'", capability.kind);
                        }
                    }
                } else {
                    // Custom capability
                    if let Some(cap) = &capability.instance {
                        cap.link(&mut linker)?;
                    } else {
                        return Err(anyhow::anyhow!(
                            "Capability '{}' requested but no capability instance registered",
                            capability_name
                        ));
                    }
                }
            }
        }
        Ok(linker)
    }

    pub(crate) async fn instantiate(
        &self,
        spec: &ComponentSpec,
        capability_registry: &CapabilityRegistry,
        env_vars: &[(String, String)],
    ) -> Result<ComponentInstance> {
        let pre = self.prepare(spec, capability_registry)?;
        let state = self.create_state(spec, capability_registry, env_vars)?;
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.memory_limiter);
        store.set_hostcall_fuel(HOSTCALL_FUEL);
        let instance = pre.instantiate_async(&mut store).await?;
        Ok(ComponentInstance::new(store, instance))
    }

    // The spec's component compiled and linked against its capabilities, on
    // first instantiation.
    fn prepare<'a>(
        &self,
        spec: &'a ComponentSpec,
        capability_registry: &CapabilityRegistry,
    ) -> Result<&'a InstancePre<ComponentState>> {
        if let Some(pre) = spec.prepared.0.get() {
            return Ok(pre);
        }
        let linker = self.create_linker(&spec.capabilities, capability_registry)?;
        let component = WasmComponent::from_binary(&self.engine, &spec.bytes)?;
        let pre = linker.instantiate_pre(&component)?;
        Ok(spec.prepared.0.get_or_init(|| pre))
    }

    fn create_state(
        &self,
        spec: &ComponentSpec,
        capability_registry: &CapabilityRegistry,
        env_vars: &[(String, String)],
    ) -> Result<ComponentState> {
        let capabilities = &spec.capabilities;

        // Build WASI context based on capabilities
        let mut wasi_builder = WasiCtxBuilder::new();

        if !env_vars.is_empty() {
            wasi_builder.envs(env_vars);
        }

        for capability_name in capabilities {
            if let Some(capability) = capability_registry.get_capability(capability_name) {
                let props = &capability.properties;
                // Match the base kind for consistent behavior with or without a version suffix.
                match split_wasi_kind(&capability.kind).0 {
                    "wasi:p2" => {
                        wasi_builder.inherit_stdio();
                        wasi_builder.inherit_network();
                        wasi_builder.allow_ip_name_lookup(true);
                        wasi_builder.allow_tcp(true);
                        wasi_builder.allow_udp(true);
                        add_preopens(&mut wasi_builder, props, capability_name)?;
                    }
                    "wasi:cli" => {
                        if props.get("inherit-stdio").and_then(|v| v.as_bool()) == Some(true) {
                            wasi_builder.inherit_stdio();
                        } else {
                            if props.get("inherit-stdin").and_then(|v| v.as_bool()) == Some(true) {
                                wasi_builder.inherit_stdin();
                            }
                            if props.get("inherit-stdout").and_then(|v| v.as_bool()) == Some(true) {
                                wasi_builder.inherit_stdout();
                            }
                            if props.get("inherit-stderr").and_then(|v| v.as_bool()) == Some(true) {
                                wasi_builder.inherit_stderr();
                            }
                        }
                    }
                    "wasi:filesystem" => {
                        add_preopens(&mut wasi_builder, props, capability_name)?;
                    }
                    "wasi:sockets" => {
                        if props.get("inherit-network").and_then(|v| v.as_bool()) == Some(true) {
                            wasi_builder.inherit_network();
                        }
                        if props.get("allow-ip-name-lookup").and_then(|v| v.as_bool()) == Some(true)
                        {
                            wasi_builder.allow_ip_name_lookup(true);
                        }
                        // Each protocol is granted on its own, not implied by
                        // inherit-network.
                        if props.get("allow-tcp").and_then(|v| v.as_bool()) == Some(true) {
                            wasi_builder.allow_tcp(true);
                        }
                        if props.get("allow-udp").and_then(|v| v.as_bool()) == Some(true) {
                            wasi_builder.allow_udp(true);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Find the wasi:http capability (if any). Its properties configure the
        // HTTP context and hooks. Matches any version; WasiHttpCtx is shared.
        let http_capability = capabilities.iter().find_map(|capability_name| {
            capability_registry
                .get_capability(capability_name)
                .filter(|cap| split_wasi_kind(&cap.kind).0 == "wasi:http")
        });
        let needs_http = http_capability.is_some();
        let http_hooks = http_capability
            .map(|cap| HttpHooks::from_properties(&cap.properties))
            .unwrap_or_default();

        // Collect capability states before creating ComponentState
        let mut extensions = HashMap::new();
        for capability_name in capabilities {
            if let Some(capability) = capability_registry.get_capability(capability_name)
                && !capability.kind.starts_with("wasi:")
                && let Some(cap) = &capability.instance
                && let Some((type_id, boxed_state)) = cap.create_state_boxed()?
            {
                match extensions.entry(type_id) {
                    Entry::Vacant(e) => {
                        e.insert(boxed_state);
                    }
                    Entry::Occupied(_) => {
                        anyhow::bail!("Duplicate state type for capability '{capability_name}'");
                    }
                }
            }
        }

        Ok(ComponentState {
            wasi_ctx: wasi_builder.build(),
            wasi_http_ctx: if needs_http {
                Some(WasiHttpCtx::new())
            } else {
                None
            },
            resource_table: ResourceTable::new(),
            http_hooks,
            memory_limiter: MemoryLimiter {
                component: spec.name.clone(),
                limit: INSTANCE_MEMORY_LIMIT,
                total: 0,
                last_growth: 0,
            },
            extensions,
        })
    }

    /// Single-use invocation: instantiate, call, drop.
    pub async fn invoke(
        &self,
        spec: &ComponentSpec,
        capability_registry: &CapabilityRegistry,
        function: Function,
        args: Vec<Val>,
        env_vars: &[(String, String)],
    ) -> Result<Option<Val>> {
        let mut instance = self
            .instantiate(spec, capability_registry, env_vars)
            .await?;

        let result = instance.call(&function, args).await.map_err(|e| {
            let holds_resource = e
                .downcast_ref::<ComponentError>()
                .is_some_and(|error| matches!(error.value, Some(Val::Resource(_))));
            if holds_resource {
                anyhow::anyhow!(
                    "function '{}' returned an error resource, which does not outlive this \
                     call; instantiate the component and use `ComponentInstance::call` instead",
                    function.function_name()
                )
            } else {
                e
            }
        })?;

        if matches!(result, Some(Val::Resource(_))) {
            return Err(anyhow::anyhow!(
                "function '{}' returned a resource, which does not outlive this call; \
                 instantiate the component and use `ComponentInstance::call` instead",
                function.function_name()
            ));
        }
        Ok(result)
    }
}

// A refused growth makes `memory.grow` return -1. Memories never shrink, and a
// store grows one memory at a time, so the last growth is the one to undo if
// it fails.
impl ResourceLimiter for MemoryLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let growth = desired.saturating_sub(current);
        if self.total.saturating_add(growth) > self.limit {
            tracing::warn!(
                component = %self.component,
                total = self.total,
                growth,
                limit = self.limit,
                "refused growing linear memory past the instance's limit"
            );
            return Ok(false);
        }
        self.total += growth;
        self.last_growth = growth;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, _error: wasmtime::Error) -> wasmtime::Result<()> {
        self.total -= self.last_growth;
        Ok(())
    }

    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

// Apply a filesystem capability's `preopens` to the WASI context.
//
// Each entry maps a host directory into the guest with explicit permissions:
//
//     [[capability.fs.preopens]]
//     host = "./data"
//     guest = "/data"
//     perms = "read-only"    # or "read-write"
//
// The `perms` configuration is required. It covers file and directory
// permissions for the preopen ("read-write" grants directory mutation).
fn add_preopens(
    builder: &mut WasiCtxBuilder,
    props: &HashMap<String, serde_json::Value>,
    capability_name: &str,
) -> Result<()> {
    let Some(value) = props.get("preopens") else {
        return Ok(());
    };
    let entries = value.as_array().ok_or_else(|| {
        anyhow::anyhow!("Capability '{capability_name}': 'preopens' must be an array")
    })?;

    for (index, entry) in entries.iter().enumerate() {
        let ctx = |detail: String| {
            anyhow::anyhow!("Capability '{capability_name}' preopen {index}: {detail}")
        };
        let field = |name: &str| -> Result<String> {
            entry
                .get(name)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| ctx(format!("missing required string '{name}'")))
        };

        let host = field("host")?;
        let guest = field("guest")?;
        let perms = match field("perms")?.as_str() {
            "read-only" => FsPerms::ReadOnly,
            "read-write" => FsPerms::ReadWrite,
            other => {
                return Err(ctx(format!(
                    "'perms' must be \"read-only\" or \"read-write\", got \"{other}\""
                )));
            }
        };

        builder
            .preopened_dir(&host, &guest, perms)
            .map_err(|e| ctx(format!("cannot open host path '{host}': {e}")))?;
    }
    Ok(())
}
