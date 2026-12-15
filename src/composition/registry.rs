use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock, RwLock};
use wasmtime::component::{HasData, InstancePre, Linker};

use super::composer::{Composable, Composer, config_component};
use super::graph::{ComponentGraph, Edge, Node};
use super::resolver::Resolvers;
use super::wit::{Parser, extract_wit};
use crate::config::processor::wit_reference;
use crate::types::{
    CapabilityDefinition, ComponentDefinition, ComponentMetadata, ComponentState, Export, Function,
    Import,
};

/// Trait implemented by host capability instances.
///
/// An instance represents a configured capability (from one TOML block).
/// Multiple TOML blocks with the same type create multiple instances.
pub trait HostCapability: Send + Sync {
    /// Fully qualified interfaces this capability provides (namespace:package/interface@version)
    fn interfaces(&self) -> Vec<String>;

    /// Add bindings to the linker. Called once per component, when it is first
    /// instantiated, so per-instance state belongs in `create_state_boxed`.
    fn link(&self, linker: &mut Linker<ComponentState>) -> wasmtime::Result<()>;

    /// Create per-component-instance state. Called once per component instantiation.
    /// Returns None if capability needs no per-instance state.
    fn create_state_boxed(&self) -> Result<Option<(TypeId, Box<dyn Any + Send>)>> {
        Ok(None)
    }
}

/// `HasData` implementation that projects `ComponentState` to a capability's state type.
///
/// Use this in `link()` when adding bindings so host impls receive only their own state
/// (the type created by `create_state_boxed`), not full `ComponentState`.
///
/// # Example
///
/// ```ignore
/// fn link(&self, linker: &mut Linker<ComponentState>) -> wasmtime::Result<()> {
///     my_capability::add_to_linker::<_, CapabilityStateHasData<MyState>>(
///         linker,
///         |state| state.get_extension_mut::<MyState>().expect("MyState not initialized"),
///     )?;
///     Ok(())
/// }
/// ```
///
/// The host impl must then be `my_capability::Host for MyState` (not `ComponentState`).
pub struct CapabilityStateHasData<T>(PhantomData<T>);

impl<T: Send + 'static> HasData for CapabilityStateHasData<T> {
    type Data<'a> = &'a mut T;
}

/// Factory function that creates a HostCapability instance from TOML config.
pub type HostCapabilityFactory =
    Box<dyn Fn(serde_json::Value) -> Result<Box<dyn HostCapability>> + Send + Sync>;

/// Macro for implementing `create_state_boxed()` with automatic TypeId inference.
///
/// The `$body` expression receives the capability instance via `$self` and can use `?`
/// for fallible operations.
///
/// # Example
///
/// ```ignore
/// impl HostCapability for MyCapability {
///     // ...
///     create_state!(this, MyState, {
///         MyState {
///             shared_resource: this.get_resource(),
///             counter: 0,
///         }
///     });
/// }
/// ```
#[macro_export]
macro_rules! create_state {
    ($self:ident, $type:ty, $body:expr) => {
        fn create_state_boxed(
            &self,
        ) -> anyhow::Result<Option<(std::any::TypeId, Box<dyn std::any::Any + Send>)>> {
            let $self = self;
            let state: $type = $body;
            Ok(Some((std::any::TypeId::of::<$type>(), Box::new(state))))
        }
    };
}

/// Macro for creating a `(&str, HostCapabilityFactory)` tuple with reduced boilerplate.
///
/// # Examples
///
/// ```ignore
/// // Without config — capability is constructed directly
/// create_capability!("greeting", GreetingCapability {
///     message: self.message.clone(),
/// })
///
/// // With config — closure receives the capability's config value
/// create_capability!("greeting", |config| {
///     let suffix = config.get("suffix").and_then(|v| v.as_str()).unwrap_or("!");
///     GreetingCapability { message: self.message.clone(), suffix: suffix.to_string() }
/// })
/// ```
#[macro_export]
macro_rules! create_capability {
    ($name:expr, |$config:ident| $body:expr) => {
        (
            $name,
            Box::new(
                move |$config: serde_json::Value| -> anyhow::Result<Box<dyn $crate::HostCapability>> {
                    Ok(Box::new($body))
                },
            ) as $crate::HostCapabilityFactory,
        )
    };
    ($name:expr, $body:expr) => {
        (
            $name,
            Box::new(
                move |_config: serde_json::Value| -> anyhow::Result<Box<dyn $crate::HostCapability>> {
                    Ok(Box::new($body))
                },
            ) as $crate::HostCapabilityFactory,
        )
    };
}

// TODO: `properties` (wasi:* only) and `instance` (custom only)
// should unify into an enum (e.g., Wasi vs Custom variants).
#[derive(Serialize, Deserialize)]
pub struct Capability {
    pub kind: String,
    pub scope: String,
    pub interfaces: Vec<String>,
    pub properties: HashMap<String, serde_json::Value>,
    #[serde(skip)]
    pub instance: Option<Box<dyn HostCapability>>,
}

impl std::fmt::Debug for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capability")
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("interfaces", &self.interfaces)
            .field(
                "instance",
                &self.instance.as_ref().map(|_| "<dyn HostCapability>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ComponentSpec {
    pub name: String,
    pub namespace: Option<String>,
    pub package: Option<String>,
    pub labels: HashMap<String, String>,
    pub bytes: Arc<[u8]>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    pub capabilities: Vec<String>,
    pub dependents: Vec<String>,
    pub functions: HashMap<String, Function>,
    /// The component as its importers compose it, its plugs not yet composed
    /// in, so that a plug shared within an importer's closure is composed
    /// once. `bytes` is its composed result.
    pub(crate) composable: Arc<Composable>,
    pub(crate) prepared: Prepared,
}

/// The component compiled and linked against its capabilities, on first
/// instantiation.
#[derive(Clone, Default)]
pub(crate) struct Prepared(pub(crate) OnceLock<InstancePre<ComponentState>>);

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = if self.0.get().is_some() {
            "prepared"
        } else {
            "not prepared"
        };
        f.write_str(state)
    }
}

#[derive(Debug, Clone)]
pub struct CapabilityRegistry {
    pub capabilities: Arc<HashMap<String, Capability>>,
}

/// Components registered during graph traversal. `seal` consumes it to produce
/// the fixed [`ComponentRegistry`].
#[derive(Debug, Clone, Default)]
pub struct BootstrapRegistry {
    components: Arc<RwLock<HashMap<String, Arc<ComponentSpec>>>>,
}

/// Every registered component, keyed by name.
#[derive(Debug, Clone, Default)]
pub struct ComponentRegistry {
    components: Arc<HashMap<String, Arc<ComponentSpec>>>,
}

impl CapabilityRegistry {
    pub fn new(capabilities: HashMap<String, Capability>) -> Self {
        Self {
            capabilities: Arc::new(capabilities),
        }
    }

    pub fn get_capability(&self, name: &str) -> Option<&Capability> {
        self.capabilities.get(name)
    }

    // TODO: replace hardcoded "any" with label selector evaluation
    pub fn verify_importable(
        &self,
        candidate: &CapabilityDefinition,
        requester: &ComponentDefinition,
    ) -> Result<()> {
        match candidate.scope.as_str() {
            "any" => Ok(()),
            scope => Err(anyhow::anyhow!(
                "Component '{}' cannot import capability '{}' (scope: '{scope}')",
                requester.name,
                candidate.name
            )),
        }
    }
}

impl BootstrapRegistry {
    /// Register a component spec.
    pub fn register(&self, spec: ComponentSpec) {
        let mut components = self.components.write().unwrap();
        components.insert(spec.name.clone(), Arc::new(spec));
    }

    /// Record that `dependent` imports `name`.
    pub fn add_dependent(&self, name: &str, dependent: &str) {
        let mut components = self.components.write().unwrap();
        if let Some(spec) = components.get_mut(name) {
            Arc::make_mut(spec).dependents.push(dependent.to_string());
        }
    }

    /// Any registered component, including "internal" ones with a leading `_`
    /// since those may be factories or providers of referenced WIT. The sealed
    /// `ComponentRegistry` hides internal names from listing and invocation.
    pub fn get_component(&self, name: &str) -> Option<Arc<ComponentSpec>> {
        let components = self.components.read().unwrap();
        components.get(name).cloned()
    }

    // TODO: replace hardcoded "any" with label selector evaluation
    pub fn get_required_import(
        &self,
        candidate: &ComponentDefinition,
        requester: &ComponentDefinition,
        _requester_metadata: &ComponentMetadata,
    ) -> Result<Arc<ComponentSpec>> {
        let component = {
            let components = self.components.read().unwrap();
            components
                .get(&candidate.name)
                .cloned()
                .expect("component must exist in registry")
        };
        match candidate.scope.as_str() {
            "any" => Ok(component),
            scope => Err(anyhow::anyhow!(
                "Component '{}' cannot import dependency '{}' (scope: '{scope}')",
                requester.name,
                candidate.name
            )),
        }
    }

    /// Pass the accumulated components to a fixed registry.
    pub fn seal(self) -> ComponentRegistry {
        let components = std::mem::take(&mut *self.components.write().unwrap());
        ComponentRegistry {
            components: Arc::new(components),
        }
    }
}

impl ComponentRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn get_components(&self) -> impl Iterator<Item = &ComponentSpec> {
        self.components
            .values()
            .map(Arc::as_ref)
            .filter(|spec| !spec.name.starts_with('_'))
    }

    pub fn get_component(&self, name: &str) -> Option<&ComponentSpec> {
        if name.starts_with('_') {
            return None;
        }
        self.components.get(name).map(Arc::as_ref)
    }
}

/// Build the capability registry from the graph's capability definitions.
pub fn build_capability_registry(
    component_graph: &ComponentGraph,
    factories: HashMap<&'static str, HostCapabilityFactory>,
) -> Result<CapabilityRegistry> {
    let mut capability_definitions = Vec::new();
    for node in component_graph.nodes() {
        if let Node::Capability(def) = &node.weight {
            capability_definitions.push(def.clone());
        }
    }
    create_capability_registry(capability_definitions, factories)
}

/// Build every component in dependency order.
pub async fn build_components(
    component_graph: &ComponentGraph,
    resolvers: &Resolvers,
    component_registry: &BootstrapRegistry,
    capability_registry: &CapabilityRegistry,
) -> Result<()> {
    let sorted_indices = component_graph.get_build_order();

    for &node_index in &sorted_indices {
        if let Node::Component(definition) = &component_graph[node_index] {
            let bytes = resolvers
                .resolve(&definition.uri)
                .await
                .map_err(|e| anyhow::anyhow!("Component '{}': {e}", definition.name))?;

            let dependencies: Vec<(&Node, &Edge)> = component_graph
                .get_dependencies(node_index)
                .map(|(index, edge)| (&component_graph[index], edge))
                .collect();

            let component_spec = process_component(
                bytes,
                definition,
                &dependencies,
                component_registry,
                capability_registry,
            )
            .await?;

            component_registry.register(component_spec);
        }
    }

    // Compute dependents from graph edges
    for &node_index in &sorted_indices {
        if let Node::Component(definition) = &component_graph[node_index] {
            for (dep_index, edge) in component_graph.get_dependencies(node_index) {
                if matches!(edge, Edge::Dependency)
                    && let Node::Component(dep_def) = &component_graph[dep_index]
                {
                    component_registry.add_dependent(&dep_def.name, &definition.name);
                }
            }
        }
    }

    Ok(())
}

fn create_capability_registry(
    capability_definitions: Vec<CapabilityDefinition>,
    factories: HashMap<&'static str, HostCapabilityFactory>,
) -> Result<CapabilityRegistry> {
    let mut capabilities = HashMap::new();

    for def in capability_definitions {
        let (interfaces, capability_instance) = if def.kind.starts_with("wasi:") {
            let interfaces = get_interfaces_for_capability(&def.kind);
            if interfaces.is_empty() {
                anyhow::bail!("Unknown capability type: '{}'", def.kind);
            }
            (interfaces, None)
        } else {
            // Custom capability
            let factory = factories.get(def.kind.as_str()).ok_or_else(|| {
                anyhow::anyhow!(
                    "Capability type '{}' not registered. Use Runtime::builder().with_capability::<T>(\"{}\")",
                    def.kind,
                    def.kind
                )
            })?;

            let config_value = serde_json::to_value(&def.properties)?;
            let cap = factory(config_value).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create capability '{}' from TOML block '{}': {}",
                    def.kind,
                    def.name,
                    e
                )
            })?;

            (cap.interfaces(), Some(cap))
        };

        let capability = Capability {
            kind: def.kind.clone(),
            scope: def.scope.clone(),
            interfaces,
            properties: def.properties,
            instance: capability_instance,
        };
        capabilities.insert(def.name, capability);
    }

    Ok(CapabilityRegistry::new(capabilities))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WasiVersion {
    P2,
    P3,
}

// Split a wasi capability kind into its base and version.
// A bare kind (no `-pN` suffix) resolves to the latest version.
pub(crate) fn split_wasi_kind(kind: &str) -> (&str, WasiVersion) {
    if let Some(base) = kind.strip_suffix("-p2") {
        (base, WasiVersion::P2)
    } else if let Some(base) = kind.strip_suffix("-p3") {
        (base, WasiVersion::P3)
    } else {
        (kind, WasiVersion::P3)
    }
}

fn get_interfaces_for_capability(kind: &str) -> Vec<String> {
    // `wasi:p2` is a bundle alias (hardcoded version), so it is matched
    // exactly rather than through split_wasi_kind.
    if kind == "wasi:p2" {
        return vec![
            "wasi:cli/environment@0.2.12".to_string(),
            "wasi:cli/exit@0.2.12".to_string(),
            "wasi:cli/stderr@0.2.12".to_string(),
            "wasi:cli/stdin@0.2.12".to_string(),
            "wasi:cli/stdout@0.2.12".to_string(),
            "wasi:cli/terminal-input@0.2.12".to_string(),
            "wasi:cli/terminal-output@0.2.12".to_string(),
            "wasi:cli/terminal-stdin@0.2.12".to_string(),
            "wasi:cli/terminal-stdout@0.2.12".to_string(),
            "wasi:cli/terminal-stderr@0.2.12".to_string(),
            "wasi:clocks/monotonic-clock@0.2.12".to_string(),
            "wasi:clocks/wall-clock@0.2.12".to_string(),
            "wasi:filesystem/preopens@0.2.12".to_string(),
            "wasi:filesystem/types@0.2.12".to_string(),
            "wasi:io/error@0.2.12".to_string(),
            "wasi:io/poll@0.2.12".to_string(),
            "wasi:io/streams@0.2.12".to_string(),
            "wasi:random/random@0.2.12".to_string(),
            "wasi:random/insecure@0.2.12".to_string(),
            "wasi:random/insecure-seed@0.2.12".to_string(),
            "wasi:sockets/tcp@0.2.12".to_string(),
            "wasi:sockets/udp@0.2.12".to_string(),
            "wasi:sockets/network@0.2.12".to_string(),
            "wasi:sockets/instance-network@0.2.12".to_string(),
            "wasi:sockets/ip-name-lookup@0.2.12".to_string(),
            "wasi:sockets/tcp-create-socket@0.2.12".to_string(),
            "wasi:sockets/udp-create-socket@0.2.12".to_string(),
        ];
    }

    let (base, version) = split_wasi_kind(kind);
    match (base, version) {
        ("wasi:cli", WasiVersion::P3) => vec![
            "wasi:cli/environment@0.3.0".to_string(),
            "wasi:cli/exit@0.3.0".to_string(),
            "wasi:cli/stdin@0.3.0".to_string(),
            "wasi:cli/stdout@0.3.0".to_string(),
            "wasi:cli/stderr@0.3.0".to_string(),
            "wasi:cli/terminal-input@0.3.0".to_string(),
            "wasi:cli/terminal-output@0.3.0".to_string(),
            "wasi:cli/terminal-stdin@0.3.0".to_string(),
            "wasi:cli/terminal-stdout@0.3.0".to_string(),
            "wasi:cli/terminal-stderr@0.3.0".to_string(),
            "wasi:cli/types@0.3.0".to_string(),
        ],
        ("wasi:cli", WasiVersion::P2) => vec![
            "wasi:cli/stdin@0.2.12".to_string(),
            "wasi:cli/stdout@0.2.12".to_string(),
            "wasi:cli/stderr@0.2.12".to_string(),
            "wasi:cli/environment@0.2.12".to_string(),
        ],
        ("wasi:clocks", WasiVersion::P3) => vec![
            "wasi:clocks/monotonic-clock@0.3.0".to_string(),
            "wasi:clocks/system-clock@0.3.0".to_string(),
            "wasi:clocks/timezone@0.3.0".to_string(),
            "wasi:clocks/types@0.3.0".to_string(),
        ],
        ("wasi:clocks", WasiVersion::P2) => vec![
            "wasi:clocks/monotonic-clock@0.2.12".to_string(),
            "wasi:clocks/wall-clock@0.2.12".to_string(),
        ],
        ("wasi:filesystem", WasiVersion::P3) => vec![
            "wasi:filesystem/preopens@0.3.0".to_string(),
            "wasi:filesystem/types@0.3.0".to_string(),
        ],
        // p2 filesystem descriptors read and write through `wasi:io` streams.
        ("wasi:filesystem", WasiVersion::P2) => vec![
            "wasi:filesystem/preopens@0.2.12".to_string(),
            "wasi:filesystem/types@0.2.12".to_string(),
            "wasi:io/error@0.2.12".to_string(),
            "wasi:io/poll@0.2.12".to_string(),
            "wasi:io/streams@0.2.12".to_string(),
        ],
        ("wasi:http", WasiVersion::P3) => vec![
            "wasi:http/client@0.3.0".to_string(),
            "wasi:http/types@0.3.0".to_string(),
        ],
        ("wasi:http", WasiVersion::P2) => vec![
            "wasi:http/outgoing-handler@0.2.12".to_string(),
            "wasi:http/types@0.2.12".to_string(),
            "wasi:io/error@0.2.12".to_string(),
            "wasi:io/poll@0.2.12".to_string(),
            "wasi:io/streams@0.2.12".to_string(),
        ],
        ("wasi:io", WasiVersion::P2) => vec![
            "wasi:io/error@0.2.12".to_string(),
            "wasi:io/poll@0.2.12".to_string(),
            "wasi:io/streams@0.2.12".to_string(),
        ],
        ("wasi:random", WasiVersion::P3) => vec![
            "wasi:random/random@0.3.0".to_string(),
            "wasi:random/insecure@0.3.0".to_string(),
            "wasi:random/insecure-seed@0.3.0".to_string(),
        ],
        ("wasi:random", WasiVersion::P2) => vec![
            "wasi:random/random@0.2.12".to_string(),
            "wasi:random/insecure@0.2.12".to_string(),
            "wasi:random/insecure-seed@0.2.12".to_string(),
        ],
        ("wasi:sockets", WasiVersion::P3) => vec![
            "wasi:sockets/types@0.3.0".to_string(),
            "wasi:sockets/ip-name-lookup@0.3.0".to_string(),
        ],
        ("wasi:sockets", WasiVersion::P2) => vec![
            "wasi:sockets/tcp@0.2.12".to_string(),
            "wasi:sockets/udp@0.2.12".to_string(),
            "wasi:sockets/network@0.2.12".to_string(),
            "wasi:sockets/instance-network@0.2.12".to_string(),
            "wasi:sockets/ip-name-lookup@0.2.12".to_string(),
            "wasi:sockets/tcp-create-socket@0.2.12".to_string(),
            "wasi:sockets/udp-create-socket@0.2.12".to_string(),
        ],
        _ => {
            vec![]
        }
    }
}

fn is_import_satisfied(import: &str, capability_interfaces: &HashSet<String>) -> bool {
    // First try exact match for performance
    if capability_interfaces.contains(import) {
        return true;
    }

    if let Some((interface_name, requested_version)) = import.rsplit_once('@')
        && let Some(requested_semver) = parse_semver(requested_version)
    {
        for available in capability_interfaces {
            if let Some((available_name, available_version)) = available.rsplit_once('@')
                && interface_name == available_name
                && let Some(available_semver) = parse_semver(available_version)
            {
                // same major, same minor, patch >= requested
                if available_semver.0 == requested_semver.0
                    && available_semver.1 == requested_semver.1
                    && available_semver.2 >= requested_semver.2
                {
                    return true;
                }
            }
        }
    }
    false
}

fn parse_semver(version: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() == 3
        && let (Ok(major), Ok(minor), Ok(patch)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        )
    {
        return Some((major, minor, patch));
    }
    None
}

// Composes `component` with its plugs, its config and the dependencies it
// imports, in one graph.
fn compose_with(component: &Composable, definition: &ComponentDefinition) -> Result<Composable> {
    if component.plugs.is_empty() {
        return Ok(component.clone());
    }
    let names: Vec<&str> = component
        .plugs
        .iter()
        .filter_map(|plug| plug.name.as_deref())
        .collect();
    let composed = Composer::compose(component).map_err(|e| {
        anyhow::anyhow!(
            "Failed composing '{}' with dependencies {names:?}: {e}",
            definition.name
        )
    })?;
    if !names.is_empty() {
        tracing::info!(
            "Composed component '{}' with dependencies {names:?}",
            definition.name
        );
    }
    Ok(composed)
}

// Turn a definition and its resolved bytes into a spec: parse, compose with
// config and dependencies, then check that every import is satisfied.
async fn process_component(
    bytes: Vec<u8>,
    definition: &ComponentDefinition,
    dependencies: &[(&Node, &Edge)],
    component_registry: &BootstrapRegistry,
    capability_registry: &CapabilityRegistry,
) -> Result<ComponentSpec> {
    let (metadata, imports, exports, mut functions) =
        Parser::parse(&bytes).map_err(|e| anyhow::anyhow!("Failed to parse component: {e}"))?;
    let mut component = Composable {
        name: Some(definition.name.clone()),
        bytes: Arc::from(bytes),
        imports,
        exports,
        plugs: Vec::new(),
    };

    // The config is a plug like the dependencies, so the component's own
    // bytes stay as resolved and identical bytes are embedded once.
    if component.imports.iter().any(is_config_store) {
        let config = resolve_wit_references(&definition.config, component_registry)
            .map_err(|e| anyhow::anyhow!("Component '{}': {e}", definition.name))?;
        let config = config_component(None, &config).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create config for component '{}': {e}",
                definition.name
            )
        })?;
        component.plugs.push(Arc::new(config));

        let config_keys: Vec<_> = definition.config.keys().collect();
        tracing::info!(
            "Component '{}' has config: {config_keys:?}",
            definition.name
        );
    } else if !definition.config.is_empty() {
        tracing::warn!(
            "Config provided for component '{}' but component doesn't import wasi:config/store",
            definition.name
        );
    }

    let mut all_capabilities = HashSet::new();

    let component_metadata = ComponentMetadata {
        name: definition.name.clone(),
        namespace: metadata.namespace.clone(),
        package: metadata.name.clone(),
        labels: definition.labels.clone(),
        dependents: None,
        exports: component.exports.clone(),
    };

    // The dependencies are plugs, composed with the component in one graph.
    for (dependency_node, edge) in dependencies {
        match dependency_node {
            Node::Component(dependency_def) => {
                let component_spec = component_registry.get_required_import(
                    dependency_def,
                    definition,
                    &component_metadata,
                )?;
                if matches!(edge, Edge::Interceptor(_)) && is_advice_component(&component.exports) {
                    // The advice wraps the component as composed so far, with
                    // its config and the dependencies before this one. Its
                    // importers get the result whole.
                    let advice = compose_with(&component, definition)?;
                    // Current component is advice; the dependency is the target.
                    // Generate a wrapper from the target, plug in advice + target.
                    let wrapper_bytes = composable_interceptor::create_from_component(
                        &component_spec.bytes,
                        &[],
                    )
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to generate interceptor wrapper for '{}' targeting '{}': {e}",
                            definition.name,
                            dependency_def.name,
                        )
                    })?;
                    let (_, wrapper_imports, wrapper_exports, _) = Parser::parse(&wrapper_bytes)
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "Failed to parse interceptor wrapper for '{}' targeting '{}': {e}",
                                definition.name,
                                dependency_def.name,
                            )
                        })?;
                    let wrapper = Composable {
                        name: None,
                        bytes: Arc::from(wrapper_bytes),
                        imports: wrapper_imports,
                        exports: wrapper_exports,
                        plugs: vec![Arc::new(advice)],
                    };
                    let composed_wrapper = Composer::compose(&wrapper).map_err(|e| {
                        anyhow::anyhow!(
                            "Failed composing interceptor wrapper with advice '{}': {e}",
                            definition.name,
                        )
                    })?;
                    let composed = Composer::compose(&Composable {
                        plugs: vec![Arc::clone(&component_spec.composable)],
                        ..composed_wrapper
                    })
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed composing '{}' with target '{}': {e}",
                            definition.name,
                            dependency_def.name,
                        )
                    })?;

                    // The composed result should be functionally equivalent to
                    // the target: same exports/functions and remaining imports
                    component = Composable {
                        name: component.name,
                        bytes: composed.bytes,
                        imports: component_spec.imports.clone(),
                        exports: component_spec.exports.clone(),
                        plugs: Vec::new(),
                    };
                    functions = component_spec.functions.clone();

                    tracing::info!(
                        "Composed advice '{}' with target '{}'",
                        definition.name,
                        dependency_def.name
                    );
                } else {
                    component.plugs.push(Arc::clone(&component_spec.composable));
                }

                all_capabilities.extend(component_spec.capabilities.iter().cloned());
            }
            Node::Capability(capability_def) => {
                capability_registry.verify_importable(capability_def, definition)?;
                all_capabilities.insert(capability_def.name.clone());
            }
        }
    }
    let composable = Arc::new(component);
    let component = compose_with(&composable, definition)?;

    let capability_interfaces: std::collections::HashSet<String> = all_capabilities
        .iter()
        .filter_map(|name| capability_registry.get_capability(name))
        .flat_map(|cap| cap.interfaces.iter().cloned())
        .collect();

    // Check for imports not satisfied by capabilities. A capability cannot yet
    // satisfy a named import.
    let Composable {
        bytes,
        imports,
        exports,
        ..
    } = component;
    let unsatisfied: Vec<String> = imports
        .iter()
        .filter(|import| {
            import.is_named()
                || import.interface_name().is_none_or(|interface| {
                    !is_import_satisfied(interface.as_str(), &capability_interfaces)
                })
        })
        .map(|import| import.to_string())
        .collect();

    if !unsatisfied.is_empty() {
        return Err(anyhow::anyhow!(
            "Component '{}' has unsatisfied imports: {:?}",
            definition.name,
            unsatisfied
        ));
    }

    Ok(ComponentSpec {
        name: definition.name.clone(),
        namespace: metadata.namespace,
        package: metadata.name,
        labels: definition.labels.clone(),
        bytes,
        imports,
        exports,
        capabilities: all_capabilities.into_iter().collect(),
        dependents: Vec::new(),
        functions,
        composable,
        prepared: Prepared::default(),
    })
}

// A copy of `config` with any `${wit(<component>)}` replaced by the referenced
// component's WIT. Every such component precedes this one in the graph.
fn resolve_wit_references(
    config: &HashMap<String, serde_json::Value>,
    component_registry: &BootstrapRegistry,
) -> Result<HashMap<String, serde_json::Value>> {
    let mut config = config.clone();
    for value in config.values_mut() {
        resolve_wit_references_in_value(value, component_registry)?;
    }
    Ok(config)
}

fn resolve_wit_references_in_value(
    value: &mut serde_json::Value,
    component_registry: &BootstrapRegistry,
) -> Result<()> {
    match value {
        serde_json::Value::String(s) => {
            if let Some(name) = wit_reference(s) {
                let spec = component_registry.get_component(name).ok_or_else(|| {
                    anyhow::anyhow!("${{wit({name})}} names a component that is not built")
                })?;
                *s = extract_wit(&spec.bytes)
                    .map_err(|e| anyhow::anyhow!("${{wit({name})}}: {e}"))?;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                resolve_wit_references_in_value(item, component_registry)?;
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                resolve_wit_references_in_value(item, component_registry)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn is_advice_component(exports: &[Export]) -> bool {
    exports.iter().any(|export| {
        export.interface_name().is_some_and(|interface| {
            interface
                .as_str()
                .starts_with("modulewise:interceptor/advice")
        })
    })
}

fn is_config_store(import: &Import) -> bool {
    import
        .interface_name()
        .is_some_and(|interface| interface.as_str().starts_with("wasi:config/store"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn registry_with_target() -> BootstrapRegistry {
        let bytes = wat::parse_str(
            r#"
            (component
                (core module $m (func (export "call")))
                (core instance $i (instantiate $m))
                (func $f (canon lift (core func $i "call")))
                (instance $target (export "call" (func $f)))
                (export "modulewise:test/target@0.1.0" (instance $target))
            )
            "#,
        )
        .expect("valid component");
        let registry = BootstrapRegistry::default();
        registry.register(spec("target", bytes));
        registry
    }

    // A spec for `bytes` with no imports, exports or dependencies.
    fn spec(name: &str, bytes: Vec<u8>) -> ComponentSpec {
        let bytes: Arc<[u8]> = Arc::from(bytes);
        let composable = Composable {
            name: Some(name.to_string()),
            bytes: Arc::clone(&bytes),
            imports: Vec::new(),
            exports: Vec::new(),
            plugs: Vec::new(),
        };
        ComponentSpec {
            name: name.to_string(),
            namespace: None,
            package: None,
            labels: HashMap::new(),
            bytes,
            imports: Vec::new(),
            exports: Vec::new(),
            capabilities: Vec::new(),
            dependents: Vec::new(),
            functions: HashMap::new(),
            composable: Arc::new(composable),
            prepared: Prepared::default(),
        }
    }

    #[test]
    fn wit_references_are_replaced_at_any_depth() {
        let config = HashMap::from([
            ("top-level".to_string(), json!("${wit(target)}")),
            ("nested".to_string(), json!({ "inner": ["${wit(target)}"] })),
            ("no-ref".to_string(), json!("just a string")),
        ]);

        let resolved = resolve_wit_references(&config, &registry_with_target()).expect("resolve");

        let target = resolved["top-level"].as_str().expect("string");
        assert!(target.contains("modulewise:test/target@0.1.0"), "{target}");
        assert_eq!(resolved["nested"]["inner"][0], resolved["top-level"]);
        assert_eq!(resolved["no-ref"], "just a string");
    }

    #[test]
    fn a_wit_reference_to_an_unbuilt_component_fails() {
        let config = HashMap::from([("target".to_string(), json!("${wit(missing)}"))]);
        let err = resolve_wit_references(&config, &registry_with_target())
            .expect_err("missing component");
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn an_internal_component_is_available_for_bootstrap_but_hidden_once_sealed() {
        let registry = BootstrapRegistry::default();
        registry.register(spec("_internal", Vec::new()));
        // A factory or a `${wit(...)}` reference may name it.
        assert!(registry.get_component("_internal").is_some());

        let sealed = registry.seal();
        assert!(sealed.get_component("_internal").is_none());
        assert_eq!(sealed.get_components().count(), 0);
    }
}
