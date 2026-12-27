#![allow(dead_code)]

use composable_runtime::composition::graph::Node;
use composable_runtime::composition::registry::{
    BootstrapRegistry, CapabilityRegistry, ComponentRegistry, build_capability_registry,
    build_components,
};
use composable_runtime::composition::resolver::Resolvers;
use composable_runtime::types::{CapabilityDefinition, ComponentDefinition};
use composable_runtime::{ComponentGraph, Runtime};
use std::collections::HashMap;
use std::io::Write;
use std::ops::Deref;
use std::path::Path;
use std::path::PathBuf;
use tempfile::{Builder, NamedTempFile};

pub struct TestFile(NamedTempFile);

impl Deref for TestFile {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        self.0.path()
    }
}

pub fn create_toml_test_file(content: &str) -> TestFile {
    let mut temp_file = Builder::new().suffix(".toml").tempfile().unwrap();
    write!(temp_file, "{}", content).unwrap();
    TestFile(temp_file)
}

pub fn create_wasm_test_file(content: &str) -> TestFile {
    let component_bytes = wat::parse_str(content).unwrap();
    let mut temp_file = Builder::new().suffix(".wasm").tempfile().unwrap();
    temp_file.write_all(&component_bytes).unwrap();
    TestFile(temp_file)
}

pub fn client_wasm() -> TestFile {
    let wat = r#"
        (component
            (core module $m
                (func (export "query"))
            )
            (core instance $i (instantiate $m))
            (func $f (canon lift (core func $i "query")))
            (instance $client (export "query" (func $f)))
            (export "modulewise:test/client@0.1.0" (instance $client))
        )
    "#;
    create_wasm_test_file(wat)
}

pub fn handler_wasm() -> TestFile {
    let wat = r#"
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
    "#;
    create_wasm_test_file(wat)
}

pub fn interceptor_wasm() -> TestFile {
    let wat = r#"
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
    "#;
    create_wasm_test_file(wat)
}

pub fn configurable_wasm() -> TestFile {
    let wat = r#"
        (component
            (import "wasi:config/store@0.2.0-rc.1" (instance))
        )
    "#;
    create_wasm_test_file(wat)
}

pub fn get_component_definition<'a>(
    graph: &'a ComponentGraph,
    name: &str,
) -> &'a ComponentDefinition {
    let index = graph
        .get_node_index(name)
        .unwrap_or_else(|| panic!("Node '{}' not found in graph", name));

    if let Node::Component(def) = &graph[index] {
        def
    } else {
        panic!("Node '{}' is not a ComponentDefinition", name);
    }
}

pub fn get_capability_definition<'a>(
    graph: &'a ComponentGraph,
    name: &str,
) -> &'a CapabilityDefinition {
    let index = graph
        .get_node_index(name)
        .unwrap_or_else(|| panic!("Node '{}' not found in graph", name));

    if let Node::Capability(def) = &graph[index] {
        def
    } else {
        panic!("Node '{}' is not a CapabilityDefinition", name);
    }
}

pub async fn build_registries_and_assert_ok(
    graph: &ComponentGraph,
) -> (ComponentRegistry, CapabilityRegistry) {
    let capability_registry =
        build_capability_registry(graph, HashMap::new()).expect("build_capability_registry failed");
    let bootstrap_registry = BootstrapRegistry::default();
    let resolvers = Resolvers::new(HashMap::new());
    let result = build_components(
        graph,
        &resolvers,
        &bootstrap_registry,
        &capability_registry,
        &Default::default(),
    )
    .await;
    assert!(
        result.is_ok(),
        "build_components failed with: {:?}",
        result.err()
    );
    (bootstrap_registry.seal(), capability_registry)
}

pub async fn load_graph_and_assert_ok(paths: &[PathBuf]) -> ComponentGraph {
    let graph_result = Runtime::builder().from_paths(paths).build_graph().await;
    assert!(
        graph_result.is_ok(),
        "Runtime::builder().build_graph() failed with: {:?}",
        graph_result.err()
    );
    graph_result.unwrap()
}
