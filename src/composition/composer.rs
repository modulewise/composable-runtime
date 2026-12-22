use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use wac_graph::{CompositionGraph, EncodeOptions, NodeId, PackageId};
use wac_types::Package;

use crate::types::{Export, Import, Interface, InterfaceName};

/// The interface every generated config component exports.
const CONFIG_STORE: &str = "wasi:config/store@0.2.0-rc.1";

/// A component during the composition phase, with the components that satisfy
/// its imports once composed.
#[derive(Debug)]
pub struct Composable {
    /// The name of its definition. A named import of the same name can be
    /// satisfied by its unnamed export of the interface. None for a component
    /// without a definition, such as a config component or an advice wrapper.
    pub name: Option<String>,
    pub bytes: Arc<[u8]>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    /// Not composed in yet, each with its own plugs. A plug shared by several
    /// components is the same `Arc`, so it is instantiated once.
    pub plugs: Vec<Arc<Composable>>,
}

impl Composable {
    /// Compose this component with its plugs, recursively, in one graph. Each
    /// of a component's imports is satisfied by at most one of its plugs, as
    /// chosen by `select_plug`, and every plug must satisfy at least one. A
    /// plug shared by several components is instantiated once, and identical
    /// bytes are embedded once. Returns the composed bytes and the imports
    /// none of its plugs satisfies.
    pub fn compose(&self) -> Result<(Arc<[u8]>, Vec<Import>)> {
        if self.plugs.is_empty() {
            return Ok((Arc::clone(&self.bytes), self.imports.clone()));
        }
        let mut composition = Composition::default();
        let (node, package, imports) = composition.add(self)?;
        let mut graph = composition.graph;

        let exports: Vec<String> = graph.types()[graph[package].ty()]
            .exports
            .keys()
            .cloned()
            .collect();
        for name in exports {
            let export = graph.alias_instance_export(node, &name)?;
            graph.export(export, &name)?;
        }

        let encode_options = EncodeOptions {
            define_components: true,
            ..Default::default()
        };

        let bytes = graph.encode(encode_options).map_err(|e| {
            anyhow::anyhow!("Failed to encode composition: {:#}", anyhow::Error::from(e))
        })?;

        Ok((Arc::from(bytes), imports))
    }
}

/// A composition being built, including the wac graph, with the node of each
/// plug and the package of each distinct bytes already in it.
#[derive(Default)]
struct Composition {
    graph: CompositionGraph,
    /// Keyed by the plug's address, since a shared plug is one `Arc`.
    nodes: HashMap<*const Composable, NodeId>,
    /// Keyed by the SHA-256 digest of the bytes.
    packages: HashMap<[u8; 32], PackageId>,
}

impl Composition {
    /// Add `component` with its plugs, recursively, wiring each import its
    /// plugs satisfy. Returns its node, its package, and the imports none of
    /// its plugs satisfies.
    fn add(&mut self, component: &Composable) -> Result<(NodeId, PackageId, Vec<Import>)> {
        let package = self.package_of(&component.bytes)?;
        let node = self.graph.instantiate(package);

        let mut used = vec![false; component.plugs.len()];
        let mut imports = Vec::new();
        for import in &component.imports {
            let Some((index, export)) = select_plug(import, &component.plugs)? else {
                imports.push(import.clone());
                continue;
            };
            used[index] = true;
            let plug_node = self.node_of(&component.plugs[index])?;
            let argument = self.graph.alias_instance_export(plug_node, &export.name)?;
            self.graph
                .set_instantiation_argument(node, &import.name, argument)?;
        }
        if let Some(index) = used.iter().position(|used| !used) {
            match &component.plugs[index].name {
                Some(name) => bail!("no import is satisfied by the exports of dependency '{name}'"),
                None => bail!("no import is satisfied by a plug's exports"),
            }
        }
        Ok((node, package, imports))
    }

    /// The node of `plug`; either the one already in the graph, or a new one.
    fn node_of(&mut self, plug: &Arc<Composable>) -> Result<NodeId> {
        if let Some(node) = self.nodes.get(&Arc::as_ptr(plug)) {
            return Ok(*node);
        }
        let (node, _, _) = self.add(plug)?;
        self.nodes.insert(Arc::as_ptr(plug), node);
        Ok(node)
    }

    /// The package of `bytes`, registered once for identical bytes.
    fn package_of(&mut self, bytes: &[u8]) -> Result<PackageId> {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if let Some(package) = self.packages.get(&digest) {
            return Ok(*package);
        }
        let package = Package::from_bytes(
            &format!("package{}", self.packages.len()),
            None,
            bytes.to_vec(),
            self.graph.types_mut(),
        )?;
        let package = self.graph.register_package(package)?;
        self.packages.insert(digest, package);
        Ok(package)
    }
}

/// A generated wasi:config/store component with the given name and values.
/// Empty config will create an empty wasi:config/store component.
pub(crate) fn config_component(
    name: Option<String>,
    config: &HashMap<String, serde_json::Value>,
) -> Result<Composable> {
    let mut properties = Vec::new();
    for (key, value) in config {
        flatten_config(key, value, &mut properties)?;
    }
    let bytes = componentized_static_config::create_component(properties)
        .map_err(|e| anyhow::anyhow!("Failed to create config component: {e}"))?;
    Ok(Composable {
        name,
        bytes: Arc::from(bytes),
        imports: Vec::new(),
        exports: vec![config_store_export()],
        plugs: Vec::new(),
    })
}

/// Whether a generated config component satisfies `import`, as
/// `select_export` matches it.
pub(crate) fn is_config_store(import: &Import) -> bool {
    select_export(import, None, &[config_store_export()]).is_some()
}

/// The export of every generated config component.
fn config_store_export() -> Export {
    let interface = InterfaceName::parse(CONFIG_STORE).expect("CONFIG_STORE is an interface name");
    Export {
        name: CONFIG_STORE.to_string(),
        interface: Some(Interface {
            name: Some(interface),
        }),
    }
}

/// The plug index along with its export that satisfies `import`, or None if no
/// such plug exists among those provided. A named export takes precedence over
/// a plug with the import's name as `select_export` ranks them. A tie produces
/// an error, so the order of the plugs is not relevant.
fn select_plug<'a>(
    import: &Import,
    plugs: &'a [Arc<Composable>],
) -> Result<Option<(usize, &'a Export)>> {
    let mut candidates: Vec<(usize, &Export)> = plugs
        .iter()
        .enumerate()
        .filter_map(|(index, plug)| {
            select_export(import, plug.name.as_deref(), &plug.exports).map(|export| (index, export))
        })
        .collect();
    // A candidate's export can match a named import by either a named export
    // or an unnamed export where the plug itself matches the import's name,
    // with the named export taking precedence. An unnamed import only matches
    // unnamed exports, so it keeps all of its candidates.
    if candidates.iter().any(|(_, export)| export.is_named()) {
        candidates.retain(|(_, export)| export.is_named());
    }
    match candidates.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(*only)),
        _ => {
            let names: Vec<&str> = candidates
                .iter()
                .filter_map(|(index, _)| plugs[*index].name.as_deref())
                .collect();
            bail!("import '{import}' is satisfied by more than one dependency: {names:?}")
        }
    }
}

/// The export, of the component named `provider`, that satisfies `import`. A
/// named import is satisfied by the named export of the same name or, if there
/// is none, by the component of the same name through its unnamed export of the
/// interface. Interface versions match on the same semver track. Inline
/// interfaces and functions match by name.
pub(crate) fn select_export<'a>(
    import: &Import,
    provider: Option<&str>,
    exports: &'a [Export],
) -> Option<&'a Export> {
    let Some(imported) = import.interface_name() else {
        // A function or an inline interface.
        return exports.iter().find(|export| {
            export.name == import.name
                && export.interface_name().is_none()
                && export.interface.is_some() == import.interface.is_some()
        });
    };
    let implements = |export: &&Export| {
        export.interface_name().is_some_and(|exported| {
            wac_graph::types::are_semver_compatible(imported.as_str(), exported.as_str())
        })
    };
    if !import.is_named() {
        return exports
            .iter()
            .filter(implements)
            .find(|export| !export.is_named());
    }
    exports
        .iter()
        .filter(implements)
        .find(|export| export.is_named() && export.name == import.name)
        .or_else(|| {
            if provider != Some(import.name.as_str()) {
                return None;
            }
            exports
                .iter()
                .filter(implements)
                .find(|export| !export.is_named())
        })
}

/// Recursively flatten nested JSON objects into dot-delimited keys.
fn flatten_config(
    prefix: &str,
    value: &serde_json::Value,
    out: &mut Vec<(String, String)>,
) -> Result<()> {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let key = format!("{prefix}.{k}");
                flatten_config(&key, v, out)?;
            }
            Ok(())
        }
        other => {
            out.push((prefix.to_string(), convert_json_value_to_string(other)?));
            Ok(())
        }
    }
}

fn convert_json_value_to_string(value: &serde_json::Value) -> Result<String> {
    match value {
        serde_json::Value::String(s) => Ok(s.clone()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        serde_json::Value::Array(arr) => {
            // Convert array to comma-separated string
            let string_items: Result<Vec<String>, _> =
                arr.iter().map(convert_json_value_to_string).collect();
            Ok(string_items?.join(","))
        }
        serde_json::Value::Object(_) => Err(anyhow::anyhow!(
            "Nested objects should be handled by flatten_config"
        )),
        serde_json::Value::Null => Err(anyhow::anyhow!("Null values not supported in config")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composition::wit::Parser;
    use wasmtime::component::{Component, Linker};
    use wasmtime::{Engine, Store};

    // Exports `test:counter/counter` with `next`, which counts its calls.
    const COUNTER: &str = r#"
        (component
            (core module $m
                (global $count (mut i32) (i32.const 0))
                (func (export "next") (result i32)
                    (global.set $count (i32.add (global.get $count) (i32.const 1)))
                    (global.get $count)))
            (core instance $i (instantiate $m))
            (func $next (result u32) (canon lift (core func $i "next")))
            (instance $counter (export "next" (func $next)))
            (export "test:counter/counter" (instance $counter)))
    "#;

    // Imports `test:counter/counter` and exports `INTERFACE`, whose `next`
    // calls the counter's.
    const CALLER: &str = r#"
        (component
            (import "test:counter/counter"
                (instance $counter (export "next" (func (result u32)))))
            (alias export $counter "next" (func $imported))
            (core func $lowered (canon lower (func $imported)))
            (core instance $imports (export "next" (func $lowered)))
            (core module $m
                (import "counter" "next" (func $next (result i32)))
                (func (export "next") (result i32) (call $next)))
            (core instance $i (instantiate $m (with "counter" (instance $imports))))
            (func $next (result u32) (canon lift (core func $i "next")))
            (instance $caller (export "next" (func $next)))
            (export "INTERFACE" (instance $caller)))
    "#;

    // Imports `test:callers/first` and `test:callers/second` and exports
    // them as they are.
    const ROOT: &str = r#"
        (component
            (import "test:callers/first"
                (instance $first (export "next" (func (result u32)))))
            (import "test:callers/second"
                (instance $second (export "next" (func (result u32)))))
            (export "test:callers/first" (instance $first))
            (export "test:callers/second" (instance $second)))
    "#;

    fn composable(name: &str, wat: &str, plugs: Vec<Arc<Composable>>) -> Arc<Composable> {
        let bytes = wat::parse_str(wat).expect("valid component");
        let (_, imports, exports, _) = Parser::parse(&bytes).expect("parsed");
        Arc::new(Composable {
            name: Some(name.to_string()),
            bytes: Arc::from(bytes),
            imports,
            exports,
            plugs,
        })
    }

    // The bytes of the root composed over the first and second callers, each
    // with the given counter.
    fn compose_root(first_counter: Arc<Composable>, second_counter: Arc<Composable>) -> Arc<[u8]> {
        let first = composable(
            "first",
            &CALLER.replace("INTERFACE", "test:callers/first"),
            vec![first_counter],
        );
        let second = composable(
            "second",
            &CALLER.replace("INTERFACE", "test:callers/second"),
            vec![second_counter],
        );
        let root = composable("root", ROOT, vec![first, second]);
        let (bytes, _) = root.compose().expect("composed");
        bytes
    }

    // The counts the first and then the second caller in `composed` get from
    // their counters.
    fn counts(composed: &[u8]) -> (u32, u32) {
        let engine = Engine::default();
        let component = Component::new(&engine, composed).expect("valid");
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &component)
            .expect("instantiated");
        let mut next = |interface: &str| {
            let exported = instance
                .get_export_index(&mut store, None, interface)
                .expect("interface");
            let next = instance
                .get_export_index(&mut store, Some(&exported), "next")
                .expect("next");
            let next = instance
                .get_typed_func::<(), (u32,)>(&mut store, &next)
                .expect("typed");
            next.call(&mut store, ()).expect("called").0
        };
        (next("test:callers/first"), next("test:callers/second"))
    }

    // How many times `needle` occurs in `bytes`.
    fn occurrences(bytes: &[u8], needle: &[u8]) -> usize {
        bytes
            .windows(needle.len())
            .filter(|window| *window == needle)
            .count()
    }

    #[test]
    fn a_plug_shared_by_two_components_is_embedded_and_instantiated_once() {
        let counter = composable("counter", COUNTER, Vec::new());
        let composed = compose_root(Arc::clone(&counter), Arc::clone(&counter));

        assert_eq!(occurrences(&composed, &counter.bytes), 1);
        assert_eq!(counts(&composed), (1, 2));
    }

    #[test]
    fn identical_bytes_in_separate_plugs_are_embedded_once_and_instantiated_for_each() {
        let first_counter = composable("first-counter", COUNTER, Vec::new());
        let second_counter = composable("second-counter", COUNTER, Vec::new());
        let composed = compose_root(Arc::clone(&first_counter), second_counter);

        assert_eq!(occurrences(&composed, &first_counter.bytes), 1);
        assert_eq!(counts(&composed), (1, 1));
    }

    // An import named `name` of `interface`.
    fn import(name: &str, interface: &str) -> Import {
        Import {
            name: name.to_string(),
            interface: Some(Interface {
                name: Some(InterfaceName::parse(interface).expect("interface name")),
            }),
        }
    }

    #[test]
    fn only_an_import_the_config_component_satisfies_is_a_config_store() {
        let store = "wasi:config/store@0.2.0-rc.1";
        assert!(is_config_store(&import(store, store)));

        let other_version = "wasi:config/store@0.3.0";
        assert!(!is_config_store(&import(other_version, other_version)));

        // A named import, which the unnamed config component can't satisfy.
        assert!(!is_config_store(&import("settings", store)));
    }
}
