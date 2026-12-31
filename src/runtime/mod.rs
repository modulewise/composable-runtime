use anyhow::Result;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::component::ComponentInstance;
use crate::composition::graph::ComponentGraph;
use crate::composition::interceptor::{INTERCEPTOR_FACTORY, compile_interceptors};
use crate::composition::materializer::{
    MaterializedGraph, Materializer, match_and_rename_capabilities,
};
use crate::composition::registry::{
    CapabilityRegistry, HostCapability, HostCapabilityFactory, build_components,
    create_capabilities,
};
use crate::composition::resolver::{OciResolver, Resolver, Resolvers};
use crate::config::loaders::{TomlLoader, WasmLoader};
use crate::config::processor::ConfigProcessor;
use crate::config::types::{ConfigHandler, DefinitionLoader};
use crate::host::ComponentHost;
#[cfg(feature = "messaging")]
use crate::message::MessagePublisher;
use crate::service::Service;
use crate::types::Component;

mod engine;
mod grpc;
pub(crate) mod host;
mod wasi;

use engine::ComponentEngine;
use host::{Bootstrapper, FactoryResolver, Host};

/// Composable Runtime for invoking Wasm Components
pub struct Runtime {
    host: Arc<Host>,
    services: Vec<Box<dyn Service>>,
    #[cfg(feature = "messaging")]
    publisher: Arc<dyn MessagePublisher>,
}

impl Runtime {
    /// Create a RuntimeBuilder
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new()
    }

    /// List all components, optionally filtered by a selector
    pub fn list_components(&self, selector: Option<&crate::selector::Selector>) -> Vec<&Component> {
        self.host.list_components(selector)
    }

    /// Get a specific component by name
    pub fn get_component(&self, name: &str) -> Option<&Component> {
        self.host.get_component(name)
    }

    /// Instantiate a component.
    ///
    /// Call one or more exports on it via [`ComponentInstance::call`].
    /// Resources it produces are no longer valid once the instance is dropped.
    pub async fn instantiate(
        &self,
        component_name: &str,
        env: Option<HashMap<String, String>>,
    ) -> Result<ComponentInstance> {
        let env_pairs: Vec<(String, String)> =
            env.map(|m| m.into_iter().collect()).unwrap_or_default();
        self.host.instantiate(component_name, &env_pairs).await
    }

    /// Get a handle to this runtime's component host.
    pub fn host(&self) -> Arc<dyn ComponentHost> {
        self.host.clone()
    }

    /// Get a message publisher for this runtime (messaging feature only).
    #[cfg(feature = "messaging")]
    pub fn publisher(&self) -> Arc<dyn MessagePublisher> {
        Arc::clone(&self.publisher)
    }

    /// Start the runtime (services, in registration order).
    ///
    /// Injects dependencies (`set_component_host`, `set_message_publisher`)
    /// into each service before calling `start()`.
    pub fn start(&self) -> Result<()> {
        let component_host: Arc<dyn ComponentHost> = self.host.clone();
        for service in &self.services {
            service.set_component_host(component_host.clone());
            #[cfg(feature = "messaging")]
            service.set_message_publisher(Arc::clone(&self.publisher));
            service.start()?;
        }
        Ok(())
    }

    /// Shutdown all services in reverse registration order.
    pub async fn shutdown(&self) {
        for service in self.services.iter().rev() {
            service.shutdown().await;
        }
    }

    /// Start the runtime and block until a shutdown signal (SIGINT/SIGTERM).
    ///
    /// Intended for long-lived processes (`composable run`).
    /// For one-off invocations, use `start()` / `shutdown().await` directly.
    pub async fn run(&self) -> Result<()> {
        self.start()?;
        wait_for_shutdown().await?;
        self.shutdown().await;
        Ok(())
    }
}

/// Builder for configuring and creating a Runtime
pub struct RuntimeBuilder {
    paths: Vec<PathBuf>,
    loaders: Vec<Box<dyn DefinitionLoader>>,
    handlers: Vec<Box<dyn ConfigHandler>>,
    services: Vec<Box<dyn Service>>,
    factories: HashMap<&'static str, HostCapabilityFactory>,
    use_default_loaders: bool,
    #[cfg(test)]
    interceptor_factory_uri: Option<String>,
}

impl RuntimeBuilder {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            loaders: Vec::new(),
            handlers: Vec::new(),
            services: Vec::new(),
            factories: HashMap::new(),
            use_default_loaders: true,
            #[cfg(test)]
            interceptor_factory_uri: None,
        }
    }

    #[cfg(test)]
    fn with_interceptor_factory(mut self, uri: impl Into<String>) -> Self {
        self.interceptor_factory_uri = Some(uri.into());
        self
    }

    /// Add a definition source path (.toml, .wasm, oci://, etc.)
    pub fn from_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.paths.push(path.into());
        self
    }

    /// Add multiple definition source paths
    pub fn from_paths(mut self, paths: &[PathBuf]) -> Self {
        self.paths.extend_from_slice(paths);
        self
    }

    /// Register a custom definition loader
    pub fn with_definition_loader(mut self, loader: Box<dyn DefinitionLoader>) -> Self {
        self.loaders.push(loader);
        self
    }

    /// Register a standalone config handler
    pub fn with_config_handler(mut self, handler: Box<dyn ConfigHandler>) -> Self {
        self.handlers.push(handler);
        self
    }

    /// Opt out of the default TomlLoader + WasmLoader
    pub fn no_default_loaders(mut self) -> Self {
        self.use_default_loaders = false;
        self
    }

    /// Register a lifecycle-managed service.
    ///
    /// The service's config handler (if any) participates in config parsing.
    /// Its capabilities are registered after config parsing. Its `start()`
    /// and `shutdown()` are called during the runtime lifecycle.
    pub fn with_service<T: Service + Default + 'static>(mut self) -> Self {
        self.services.push(Box::new(T::default()));
        self
    }

    /// Register a host capability type for the given name.
    ///
    /// The name corresponds to the `type` value in `[capability.*]` TOML blocks.
    ///
    /// If the config is empty and deserialization fails,
    /// falls back to `Default::default()`.
    pub fn with_capability<T>(mut self, name: &'static str) -> Self
    where
        T: HostCapability + DeserializeOwned + Default + 'static,
    {
        self.factories.insert(
            name,
            Box::new(
                |config: serde_json::Value| -> Result<Box<dyn HostCapability>> {
                    match serde_json::from_value::<T>(config.clone()) {
                        Ok(instance) => Ok(Box::new(instance)),
                        Err(e) => {
                            if config == serde_json::json!({}) {
                                Ok(Box::new(T::default()))
                            } else {
                                Err(e.into())
                            }
                        }
                    }
                },
            ),
        );
        self
    }

    /// Build the finalized ComponentGraph (after config processing, early
    /// typing, factory execution, and `[interceptor.*]` application).
    pub async fn build_graph(self) -> Result<ComponentGraph> {
        let materialized = self.materialize().await?;
        Ok(materialized.materialized.graph)
    }

    /// Build the Runtime: load config, materialize graph, compose components,
    /// and create the component host.
    pub async fn build(self) -> Result<Runtime> {
        let MaterializedRuntime {
            materialized,
            bootstrapper,
            resolvers,
            services,
            #[cfg(feature = "messaging")]
            publisher,
        } = self.materialize().await?;

        // Resolvers are only needed during materialization (early reads and factories).
        drop(resolvers);

        build_components(
            &materialized.graph,
            &materialized.preloaded,
            &bootstrapper.component_registry,
            &bootstrapper.capability_registry,
        )?;

        let bootstrapper = Arc::into_inner(bootstrapper)
            .expect("resolvers dropped, so the bootstrapper is unshared");

        Ok(Runtime {
            host: Arc::new(bootstrapper.into_host()),
            services,
            #[cfg(feature = "messaging")]
            publisher,
        })
    }

    #[allow(unused_mut)]
    async fn materialize(mut self) -> Result<MaterializedRuntime> {
        // Auto-register MessagingService when feature is enabled
        #[cfg(feature = "messaging")]
        let messaging_publisher: Arc<dyn MessagePublisher> = {
            let svc = crate::messaging::MessagingService::new();
            let publisher = svc.publisher();
            self.services.push(Box::new(svc));
            publisher
        };

        // Configuration processing
        let mut processor = ConfigProcessor::new();
        if self.use_default_loaders {
            processor.add_loader(Box::new(TomlLoader::new()));
            processor.add_loader(Box::new(WasmLoader::new()));
        }
        for loader in self.loaders {
            processor.add_loader(loader);
        }
        for handler in self.handlers {
            processor.add_handler(handler);
        }
        for service in &self.services {
            if let Some(handler) = service.config_handler() {
                processor.add_handler(handler);
            }
        }
        let (components, mut capabilities, interceptors) = processor.process(&self.paths)?;

        // Collect capability factories from both with_capability and service registrations
        let mut factories = self.factories;
        for service in &self.services {
            for (name, factory) in service.capabilities() {
                factories.insert(name, factory);
            }
        }

        // Capabilities first, since they depend on no components.
        let mut capabilities_map = create_capabilities(&capabilities, factories)?;
        let mut compiled_interceptors =
            compile_interceptors(interceptors, &components, &capabilities)?;
        let matched_capabilities = match_and_rename_capabilities(
            &mut capabilities,
            &mut capabilities_map,
            &mut compiled_interceptors,
        )?;
        let capability_registry = CapabilityRegistry::new(capabilities_map);

        // The traverser of the graph and builder of the component registry.
        let bootstrapper = Arc::new(Bootstrapper::new(
            ComponentEngine::new()?,
            capability_registry,
        ));

        // The factory resolver invokes components as they are built, so it
        // needs the bootstrapper. The others need nothing from the runtime.
        let resolvers = Arc::new(Resolvers::new(HashMap::from([
            (
                "oci",
                Box::new(OciResolver::new().await?) as Box<dyn Resolver>,
            ),
            (
                "factory",
                Box::new(FactoryResolver::new(bootstrapper.clone())) as Box<dyn Resolver>,
            ),
        ])));

        #[cfg(test)]
        let interceptor_factory_uri = self
            .interceptor_factory_uri
            .as_deref()
            .unwrap_or(INTERCEPTOR_FACTORY);
        #[cfg(not(test))]
        let interceptor_factory_uri = INTERCEPTOR_FACTORY;

        // Materialization: early byte reads, factory execution, and interception
        let materialized = Materializer::new(
            &resolvers,
            &bootstrapper.component_registry,
            &bootstrapper.capability_registry,
            interceptor_factory_uri,
        )
        .materialize(
            components,
            capabilities,
            compiled_interceptors,
            matched_capabilities,
        )
        .await?;

        Ok(MaterializedRuntime {
            materialized,
            bootstrapper,
            resolvers,
            services: self.services,
            #[cfg(feature = "messaging")]
            publisher: messaging_publisher,
        })
    }
}

struct MaterializedRuntime {
    materialized: MaterializedGraph,
    bootstrapper: Arc<Bootstrapper>,
    resolvers: Arc<Resolvers>,
    services: Vec<Box<dyn Service>>,
    #[cfg(feature = "messaging")]
    publisher: Arc<dyn MessagePublisher>,
}

async fn wait_for_shutdown() -> Result<()> {
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = ctrl_c => result?,
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    ctrl_c.await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Val;
    use std::io::Write;

    fn local_interceptor_factory() -> Option<PathBuf> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("components/lib/interceptor-factory.wasm");
        if path.exists() {
            Some(path)
        } else {
            eprintln!(
                "skipping: {} not built (run components/build.sh)",
                path.display()
            );
            None
        }
    }

    fn write_temp_file(suffix: &str, bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    fn component_from_wit(wit: &str, world_name: &str, core_wat: &str) -> tempfile::NamedTempFile {
        let mut resolve = wit_parser::Resolve::default();
        let pkg = resolve.push_str("test.wit", wit).expect("parse WIT");
        let world = resolve
            .select_world(&[pkg], Some(world_name))
            .expect("select world");
        let mut core = wat::parse_str(core_wat).expect("parse core WAT");
        wit_component::embed_component_metadata(
            &mut core,
            &resolve,
            world,
            wit_component::StringEncoding::UTF8,
            false,
        )
        .expect("embed component metadata");
        let bytes = wit_component::ComponentEncoder::default()
            .module(&core)
            .expect("set module")
            .encode()
            .expect("encode component");
        write_temp_file(".wasm", &bytes)
    }

    /// Self-contained `composable:interceptor/advice@0.1.0` component whose
    /// `after` multiplies any `num-s64(n)` return value by 10.
    fn advice_wasm() -> tempfile::NamedTempFile {
        let wit = format!(
            "{}\nworld advice-world {{ export advice; }}\n",
            include_str!("../../components/interceptor/wit/package.wit")
        );
        let core_wat = r#"
            (module
                (import "[export]composable:interceptor/advice@0.1.0" "[resource-new]invocation"
                    (func $new (param i32) (result i32)))
                (memory (export "memory") 1)
                (global $bump (mut i32) (i32.const 1024))
                (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
                    (local $mask i32)
                    (local $ptr i32)
                    (local.set $mask (i32.sub (local.get 2) (i32.const 1)))
                    (local.set $ptr (i32.and (i32.add (global.get $bump) (local.get $mask)) (i32.xor (local.get $mask) (i32.const -1))))
                    (global.set $bump (i32.add (local.get $ptr) (local.get 3)))
                    (local.get $ptr)
                )
                (func (export "composable:interceptor/advice@0.1.0#[constructor]invocation")
                    (param i32 i32 i32 i32) (result i32)
                    (call $new (i32.const 0))
                )
                (func (export "composable:interceptor/advice@0.1.0#[method]invocation.before")
                    (param i32) (result i32)
                    (i32.store8 (i32.const 64) (i32.const 0))
                    (i32.store (i32.const 68) (i32.const 0))
                    (i32.store (i32.const 72) (i32.const 0))
                    (i32.const 64)
                )
                (func (export "composable:interceptor/advice@0.1.0#[method]invocation.after")
                    (param $self i32) (param $opt i32) (param $vdisc i32) (param $payload i64) (param $extra i32) (result i32)
                    (i32.store8 (i32.const 128) (i32.const 0))
                    (i32.store8 (i32.const 136) (local.get $opt))
                    (i32.store8 (i32.const 144) (local.get $vdisc))
                    (if (i32.and (i32.eq (local.get $opt) (i32.const 1)) (i32.eq (local.get $vdisc) (i32.const 1)))
                        (then
                            (i64.store (i32.const 152) (i64.mul (local.get $payload) (i64.const 10)))
                        )
                        (else
                            (i64.store (i32.const 152) (local.get $payload))
                        )
                    )
                    (i32.const 128)
                )
            )
        "#;
        component_from_wit(&wit, "advice-world", core_wat)
    }

    fn async_math_wasm() -> tempfile::NamedTempFile {
        let wat = r#"
            (component
                (core module $m
                    (import "" "task.return" (func $task.return (param i32)))
                    (func (export "double") (param $n i32) (result i32)
                        (call $task.return (i32.mul (local.get $n) (i32.const 2)))
                        (i32.const 0)
                    )
                    (func (export "double-cb") (param i32 i32 i32) (result i32)
                        unreachable
                    )
                )
                (core func $task.return (canon task.return (result s32)))
                (core instance $i (instantiate $m
                    (with "" (instance (export "task.return" (func $task.return))))
                ))
                (func $double async (param "n" s32) (result s32)
                    (canon lift (core func $i "double") async
                        (callback (core func $i "double-cb"))
                    )
                )
                (instance $math (export "double" (func $double)))
                (export "test:async/math@0.1.0" (instance $math))
            )
        "#;
        let bytes = wat::parse_str(wat).expect("parse async math WAT");
        write_temp_file(".wasm", &bytes)
    }

    #[tokio::test]
    async fn advice_wraps_async_target_end_to_end() {
        let Some(factory_wasm) = local_interceptor_factory() else {
            return;
        };
        let target_wasm = async_math_wasm();
        let advice = advice_wasm();

        let toml = format!(
            r#"
            [component.math]
            uri = "{}"
            interceptors = ["advice"]

            [component.advice]
            uri = "{}"
            "#,
            target_wasm.path().display(),
            advice.path().display(),
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let runtime = Runtime::builder()
            .from_path(toml_file.path())
            .with_interceptor_factory(factory_wasm.to_string_lossy())
            .build()
            .await
            .expect("runtime build");

        let mut instance = runtime
            .instantiate("math", None)
            .await
            .expect("instantiate");
        let math = runtime.get_component("math").expect("math component");
        let func = math.functions.get("math.double").expect("math.double");

        // target computes 3 * 2 = 6; advice multiplies num-s64 return by 10 => 60.
        let result = instance
            .call(func, vec![Val::Json(serde_json::json!(3))])
            .await
            .expect("async call");
        assert_eq!(result.unwrap().into_json().unwrap(), serde_json::json!(60));
    }

    #[tokio::test]
    async fn advice_on_target_exporting_defined_resource_reports_unsupported() {
        let Some(factory_wasm) = local_interceptor_factory() else {
            return;
        };
        let wit = r#"
            package test:handles@0.1.0;

            interface store {
                resource handle {
                    constructor(v: s32);
                    get: func() -> s32;
                }
            }

            world provider {
                export store;
            }
        "#;
        let core_wat = r#"
            (module
                (import "[export]test:handles/store@0.1.0" "[resource-new]handle"
                    (func $new (param i32) (result i32)))
                (func (export "test:handles/store@0.1.0#[constructor]handle") (param i32) (result i32)
                    (call $new (local.get 0))
                )
                (func (export "test:handles/store@0.1.0#[method]handle.get") (param i32) (result i32)
                    (local.get 0)
                )
            )
        "#;
        let provider = component_from_wit(wit, "provider", core_wat);
        let advice = advice_wasm();

        let toml = format!(
            r#"
            [component.store]
            uri = "{}"
            interceptors = ["advice"]

            [component.advice]
            uri = "{}"
            "#,
            provider.path().display(),
            advice.path().display(),
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let err = Runtime::builder()
            .from_path(toml_file.path())
            .with_interceptor_factory(factory_wasm.to_string_lossy())
            .build()
            .await
            .err()
            .expect("composable-factory does not yet support exporting a resource");
        assert!(
            err.to_string()
                .contains("exporting a resource is not supported"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn interceptor_advice_with_patterns_only_wraps_matching_functions() {
        let Some(factory_wasm) = local_interceptor_factory() else {
            return;
        };
        let two_fn_wit = r#"
            package test:math2@0.1.0;

            interface ops {
                double: func(x: s64) -> s64;
                triple: func(x: s64) -> s64;
            }

            world provider {
                export ops;
            }
        "#;
        let core_wat = r#"
            (module
                (func (export "test:math2/ops@0.1.0#double") (param i64) (result i64)
                    (i64.mul (local.get 0) (i64.const 2))
                )
                (func (export "test:math2/ops@0.1.0#triple") (param i64) (result i64)
                    (i64.mul (local.get 0) (i64.const 3))
                )
            )
        "#;
        let provider = component_from_wit(two_fn_wit, "provider", core_wat);
        let advice = advice_wasm();

        let toml = format!(
            r#"
            [component.math]
            uri = "{}"

            [interceptor.wrap-double-only]
            uri = "{}"
            target = "exports contains test:math2/ops"
            patterns = ["*double"]
            "#,
            provider.path().display(),
            advice.path().display(),
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let runtime = Runtime::builder()
            .from_path(toml_file.path())
            .with_interceptor_factory(factory_wasm.to_string_lossy())
            .build()
            .await
            .expect("runtime build");

        let mut inst = runtime
            .instantiate("math", None)
            .await
            .expect("instantiate");
        let comp = runtime.get_component("math").unwrap();

        // double matched `*double`: (4 * 2) * 10 = 80.
        let double_fn = comp.functions.get("ops.double").unwrap();
        let res = inst
            .call(double_fn, vec![Val::Json(serde_json::json!(4))])
            .await
            .unwrap();
        assert_eq!(res.unwrap().into_json().unwrap(), serde_json::json!(80));

        // triple did NOT match `*double`: passed through untouched (4 * 3 = 12).
        let triple_fn = comp.functions.get("ops.triple").unwrap();
        let res = inst
            .call(triple_fn, vec![Val::Json(serde_json::json!(4))])
            .await
            .unwrap();
        assert_eq!(res.unwrap().into_json().unwrap(), serde_json::json!(12));
    }

    #[tokio::test]
    async fn factory_component_is_intercepted_before_invocation() {
        let Some(factory_wasm) = local_interceptor_factory() else {
            return;
        };
        let provider = async_math_wasm();
        let advice = advice_wasm();

        // Advice component whose `before` returns BeforeAction::Error("factory-intercepted"),
        // proving `[interceptor.guard-factory]` wrapped `fac` before `factory:fac` ran.
        let reject_advice_wit = format!(
            "{}\nworld reject-advice {{ export advice; }}",
            include_str!("../../components/interceptor/wit/package.wit")
        );
        let reject_advice_wat = r#"
            (module
                (import "[export]composable:interceptor/advice@0.1.0" "[resource-new]invocation"
                    (func $new (param i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 0) "factory-intercepted")
                (global $bump (mut i32) (i32.const 1024))
                (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
                    (local $mask i32)
                    (local $ptr i32)
                    (local.set $mask (i32.sub (local.get 2) (i32.const 1)))
                    (local.set $ptr (i32.and (i32.add (global.get $bump) (local.get $mask)) (i32.xor (local.get $mask) (i32.const -1))))
                    (global.set $bump (i32.add (local.get $ptr) (local.get 3)))
                    (local.get $ptr)
                )
                (func (export "composable:interceptor/advice@0.1.0#[constructor]invocation")
                    (param i32 i32 i32 i32) (result i32)
                    (call $new (i32.const 0))
                )
                (func (export "composable:interceptor/advice@0.1.0#[method]invocation.before")
                    (param i32) (result i32)
                    (i32.store8 (i32.const 64) (i32.const 2))
                    (i32.store (i32.const 68) (i32.const 0))
                    (i32.store (i32.const 72) (i32.const 19))
                    (i32.const 64)
                )
                (func (export "composable:interceptor/advice@0.1.0#[method]invocation.after")
                    (param i32 i32 i32 i64 i32) (result i32)
                    (i32.store8 (i32.const 128) (i32.const 0))
                    (i32.store8 (i32.const 136) (i32.const 0))
                    (i32.const 128)
                )
            )
        "#;
        let reject_advice =
            component_from_wit(&reject_advice_wit, "reject-advice", reject_advice_wat);

        let toml = format!(
            r#"
            [component.base]
            uri = "{}"

            [component.adv]
            uri = "{}"

            [component.fac]
            uri = "{}"
            config.wit = "${{wit(base)}}"

            [component.generated]
            uri = "factory:fac"
            imports = ["base", "adv"]

            [interceptor.guard-factory]
            uri = "{}"
            target = "name=fac,exports contains composable:factory/factory"
            "#,
            provider.path().display(),
            advice.path().display(),
            factory_wasm.display(),
            reject_advice.path().display(),
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let err = Runtime::builder()
            .from_path(toml_file.path())
            .with_interceptor_factory(factory_wasm.to_string_lossy())
            .build()
            .await
            .err()
            .expect("intercepted factory must trap in advice before()");
        assert!(
            err.to_string().contains("factory 'fac' failed to build"),
            "expected advice to intercept factory before invocation, got: {err:#}"
        );
    }

    // --- Relocated internal build/registry unit tests ---

    use crate::composition::graph::Node;
    use crate::composition::registry::ComponentRegistry;
    use crate::types::{CapabilityDefinition, ComponentDefinition, FunctionParam};

    fn create_wasm_file(wat_src: &str) -> tempfile::NamedTempFile {
        let bytes = wat::parse_str(wat_src).expect("valid WAT");
        write_temp_file(".wasm", &bytes)
    }

    fn client_wasm() -> tempfile::NamedTempFile {
        create_wasm_file(
            r#"
            (component
                (core module $m (func (export "query")))
                (core instance $i (instantiate $m))
                (func $f (canon lift (core func $i "query")))
                (instance $client (export "query" (func $f)))
                (export "modulewise:test/client@0.1.0" (instance $client))
            )
            "#,
        )
    }

    fn handler_wasm() -> tempfile::NamedTempFile {
        create_wasm_file(
            r#"
            (component
                (import "modulewise:test/client@0.1.0" (instance $client
                    (export "query" (func))
                ))
                (core func $query (canon lower (func $client "query")))
                (core module $handler_module
                    (import "" "query" (func $client_import))
                    (func (export "handle") (call $client_import))
                )
                (core instance $handler_instance (instantiate $handler_module
                    (with "" (instance (export "query" (func $query))))
                ))
                (func $handle_lifted (canon lift (core func $handler_instance "handle")))
                (instance $handler (export "handle" (func $handle_lifted)))
                (export "modulewise:test/handler@0.1.0" (instance $handler))
            )
            "#,
        )
    }

    fn interceptor_wasm() -> tempfile::NamedTempFile {
        create_wasm_file(
            r#"
            (component
                (import "modulewise:test/client@0.1.0" (instance $client
                    (export "query" (func))
                ))
                (core func $query (canon lower (func $client "query")))
                (core module $interceptor_module
                    (import "" "query" (func $client_import))
                    (func (export "query") (call $client_import))
                )
                (core instance $interceptor_instance (instantiate $interceptor_module
                    (with "" (instance (export "query" (func $query))))
                ))
                (func $query_lifted (canon lift (core func $interceptor_instance "query")))
                (instance $interceptor (export "query" (func $query_lifted)))
                (export "modulewise:test/client@0.1.0" (instance $interceptor))
            )
            "#,
        )
    }

    fn configurable_wasm() -> tempfile::NamedTempFile {
        create_wasm_file(
            r#"
            (component
                (import "wasi:config/store@0.2.0-rc.1" (instance))
            )
            "#,
        )
    }

    async fn build_registries(
        paths: &[PathBuf],
    ) -> (ComponentGraph, ComponentRegistry, CapabilityRegistry) {
        let MaterializedRuntime {
            materialized,
            bootstrapper,
            resolvers,
            ..
        } = Runtime::builder()
            .from_paths(paths)
            .materialize()
            .await
            .expect("materialize failed");
        drop(resolvers);
        build_components(
            &materialized.graph,
            &materialized.preloaded,
            &bootstrapper.component_registry,
            &bootstrapper.capability_registry,
        )
        .expect("build_components failed");
        let bootstrapper = Arc::into_inner(bootstrapper).expect("bootstrapper unshared");
        (
            materialized.graph,
            bootstrapper.component_registry.seal(),
            bootstrapper.capability_registry,
        )
    }

    fn get_component_def<'a>(graph: &'a ComponentGraph, name: &str) -> &'a ComponentDefinition {
        let index = graph
            .get_node_index(name)
            .unwrap_or_else(|| panic!("Node '{name}' not found in graph"));
        match &graph[index] {
            Node::Component(def) => def,
            _ => panic!("Node '{name}' is not a ComponentDefinition"),
        }
    }

    fn get_capability_def<'a>(graph: &'a ComponentGraph, name: &str) -> &'a CapabilityDefinition {
        let index = graph
            .get_node_index(name)
            .unwrap_or_else(|| panic!("Node '{name}' not found in graph"));
        match &graph[index] {
            Node::Capability(def) => def,
            _ => panic!("Node '{name}' is not a CapabilityDefinition"),
        }
    }

    #[tokio::test]
    async fn empty_config() {
        let wasm = configurable_wasm();
        let (_graph, component_registry, _capability_registry) =
            build_registries(&[wasm.path().to_path_buf()]).await;

        assert_eq!(component_registry.get_components().count(), 1);
        let component = component_registry.get_components().next().unwrap();
        assert_eq!(component.imports.len(), 0);
    }

    #[tokio::test]
    async fn config_value() {
        let wasm = configurable_wasm();
        let toml = format!(
            r#"
            [component.test-component]
            uri = "{}"
            config.foo = "42"
            "#,
            wasm.path().to_string_lossy()
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let (_graph, component_registry, _capability_registry) =
            build_registries(&[toml_file.path().to_path_buf()]).await;

        assert_eq!(component_registry.get_components().count(), 1);
        let component = component_registry.get_components().next().unwrap();
        assert_eq!(component.imports.len(), 0);
    }

    #[tokio::test]
    async fn test_direct_wasm_file() {
        let wasm = client_wasm();
        let (graph, component_registry, _capability_registry) =
            build_registries(&[wasm.path().to_path_buf()]).await;

        assert_eq!(graph.nodes().count(), 1);
        let node = graph.nodes().next().unwrap();
        if let Node::Component(def) = &node.weight {
            assert_eq!(def.uri, wasm.path().to_string_lossy());
            assert_eq!(def.imports.len(), 0);
        } else {
            panic!("Node was not a component");
        }

        assert_eq!(component_registry.get_components().count(), 1);
        let component = component_registry.get_components().next().unwrap();
        assert_eq!(
            component.name,
            wasm.path().file_stem().unwrap().to_string_lossy()
        );
        assert_eq!(component.imports.len(), 0);
        let exports: Vec<_> = component.exports.iter().map(|e| e.to_string()).collect();
        assert_eq!(exports, ["modulewise:test/client@0.1.0"]);
        assert_eq!(component.capabilities.len(), 0);
        assert_eq!(component.functions.len(), 1);
        let function = component.functions.get("client.query").unwrap();
        assert_eq!(function.params(), Vec::<FunctionParam>::new());
        assert_eq!(function.result(), None);
        assert_eq!(
            function.interface_name().map(|i| i.as_str()),
            Some("modulewise:test/client@0.1.0")
        );
    }

    #[tokio::test]
    async fn test_imports_and_scope() {
        let client = client_wasm();
        let handler = handler_wasm();
        let toml = format!(
            r#"
            [capability.infra]
            type = "wasi:io-p2"
            scope = "any"

            [component.client]
            uri = "{}"
            imports = ["infra"]
            scope = "any"

            [component.handler]
            uri = "{}"
            imports = ["client"]
            "#,
            client.path().display(),
            handler.path().display()
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let (graph, component_registry, capability_registry) =
            build_registries(&[toml_file.path().to_path_buf()]).await;

        let infra_def = get_capability_def(&graph, "infra");
        assert_eq!(infra_def.kind, "wasi:io-p2");
        assert_eq!(infra_def.scope, "any");

        let client_def = get_component_def(&graph, "client");
        assert_eq!(client_def.uri, client.path().to_string_lossy());
        assert_eq!(client_def.imports, vec!["infra"]);
        assert_eq!(client_def.scope, "any");

        let handler_def = get_component_def(&graph, "handler");
        assert_eq!(handler_def.uri, handler.path().to_string_lossy());
        assert_eq!(handler_def.imports, vec!["client"]);
        assert_eq!(handler_def.scope, "any");

        assert_eq!(
            capability_registry.get_capability("infra").unwrap().kind,
            "wasi:io-p2"
        );
        assert_eq!(component_registry.get_components().count(), 2);

        let handler_spec = component_registry.get_component("handler").unwrap();
        assert_eq!(handler_spec.name, "handler");
        assert_eq!(handler_spec.imports.len(), 0);
        let exports: Vec<_> = handler_spec.exports.iter().map(|e| e.to_string()).collect();
        assert_eq!(exports, ["modulewise:test/handler@0.1.0"]);
        assert_eq!(handler_spec.capabilities, ["infra"]);
        assert_eq!(handler_spec.functions.len(), 1);
        let function = handler_spec.functions.get("handler.handle").unwrap();
        assert!(function.params().is_empty());
        assert_eq!(function.result(), None);
        assert_eq!(
            function.interface_name().map(|i| i.as_str()),
            Some("modulewise:test/handler@0.1.0")
        );
    }

    #[tokio::test]
    async fn test_simple_interceptor() {
        let client = client_wasm();
        let ic = interceptor_wasm();
        let handler = handler_wasm();
        let toml = format!(
            r#"
            [component.client]
            uri = "{}"
            interceptors = ["interceptor"]

            [component.interceptor]
            uri = "{}"

            [component.handler]
            uri = "{}"
            imports = ["client"]
            "#,
            client.path().display(),
            ic.path().display(),
            handler.path().display()
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let (graph, component_registry, _capability_registry) =
            build_registries(&[toml_file.path().to_path_buf()]).await;

        let original_def = get_component_def(&graph, "_client$0");
        assert_eq!(original_def.uri, client.path().to_string_lossy());

        let interceptor_def = get_component_def(&graph, "client");
        assert_eq!(interceptor_def.uri, ic.path().to_string_lossy());

        let handler_def = get_component_def(&graph, "handler");
        assert_eq!(handler_def.imports, vec!["client"]);

        let handler_index = graph.get_node_index("handler").unwrap();
        let dependencies: Vec<_> = graph.get_dependencies(handler_index).collect();
        assert_eq!(dependencies.len(), 1);
        let (dep_index, _) = dependencies[0];
        let Node::Component(dep) = &graph[dep_index] else {
            unreachable!()
        };
        assert_eq!(dep.name, "client");

        assert_eq!(component_registry.get_components().count(), 2);
        let handler_spec = component_registry.get_component("handler").unwrap();
        assert_eq!(handler_spec.name, "handler");
        assert_eq!(handler_spec.imports.len(), 0);
        let exports: Vec<_> = handler_spec.exports.iter().map(|e| e.to_string()).collect();
        assert_eq!(exports, ["modulewise:test/handler@0.1.0"]);
        assert_eq!(handler_spec.capabilities.len(), 0);
        assert_eq!(handler_spec.functions.len(), 1);
        let function = handler_spec.functions.get("handler.handle").unwrap();
        assert_eq!(function.params(), Vec::<FunctionParam>::new());
        assert_eq!(function.result(), None);
        assert_eq!(
            function.interface_name().map(|i| i.as_str()),
            Some("modulewise:test/handler@0.1.0")
        );
    }

    #[tokio::test]
    async fn test_multiple_interceptors() {
        let client = client_wasm();
        let ic = interceptor_wasm();
        let handler = handler_wasm();
        let toml = format!(
            r#"
            [component.client]
            uri = "{}"
            interceptors = ["outer-interceptor", "inner-interceptor"]

            [component.outer-interceptor]
            uri = "{}"

            [component.inner-interceptor]
            uri = "{}"

            [component.handler]
            uri = "{}"
            imports = ["client"]
            "#,
            client.path().display(),
            ic.path().display(),
            ic.path().display(),
            handler.path().display()
        );
        let toml_file = write_temp_file(".toml", toml.as_bytes());
        let (graph, component_registry, _capability_registry) =
            build_registries(&[toml_file.path().to_path_buf()]).await;

        let dep_name = |node_name: &str| {
            let index = graph.get_node_index(node_name).unwrap();
            let deps: Vec<_> = graph.get_dependencies(index).collect();
            assert_eq!(deps.len(), 1);
            let Node::Component(def) = &graph[deps[0].0] else {
                unreachable!()
            };
            def.name.clone()
        };

        assert_eq!(dep_name("handler"), "client");
        assert_eq!(dep_name("client"), "_client$1");
        assert_eq!(dep_name("_client$1"), "_client$0");
        assert_eq!(component_registry.get_components().count(), 2);
    }
}
