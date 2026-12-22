mod common;

#[tokio::test]
async fn test_simple_interceptor() {
    let client_wasm = common::client_wasm();
    let interceptor_wasm = common::interceptor_wasm();
    let handler_wasm = common::handler_wasm();

    let toml_content = format!(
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
        client_wasm.display(),
        interceptor_wasm.display(),
        handler_wasm.display()
    );

    let toml_file = common::create_toml_test_file(&toml_content);
    let graph = common::load_graph_and_assert_ok(&[toml_file.to_path_buf()]);

    // The original client is renamed to _client$0.
    let original_def = common::get_component_definition(&graph, "_client$0");
    assert_eq!(
        original_def.uri,
        client_wasm.to_path_buf().to_string_lossy()
    );

    // The outermost (only) interceptor takes over the "client" name.
    let interceptor_def = common::get_component_definition(&graph, "client");
    assert_eq!(
        interceptor_def.uri,
        interceptor_wasm.to_path_buf().to_string_lossy()
    );

    let handler_def = common::get_component_definition(&graph, "handler");
    assert_eq!(handler_def.imports, vec!["client"]);

    // Handler's dependency resolves to the outermost interceptor (named "client").
    let handler_index = graph.get_node_index("handler").unwrap();
    let dependencies: Vec<_> = graph.get_dependencies(handler_index).collect();
    assert_eq!(dependencies.len(), 1);

    let (dep_index, _) = dependencies[0];
    let dep_name =
        if let composable_runtime::composition::graph::Node::Component(def) = &graph[dep_index] {
            &def.name
        } else {
            unreachable!()
        };
    assert_eq!(dep_name, "client");

    let (component_registry, _capability_registry) =
        common::build_registries_and_assert_ok(&graph).await;

    // Public components: client (outermost interceptor), handler.
    // _client$0 is internal, interceptor template is excluded.
    assert_eq!(component_registry.get_components().count(), 2);
    let handler = component_registry.get_component("handler").unwrap();
    assert_eq!(handler.name, "handler");
    assert_eq!(handler.imports.len(), 0);
    let exports: Vec<_> = handler.exports.iter().map(|e| e.to_string()).collect();
    assert_eq!(exports, ["modulewise:test/handler@0.1.0"]);
    assert_eq!(handler.capabilities.len(), 0);
    let functions = handler.functions.clone();
    assert_eq!(functions.len(), 1);
    let function = functions.get("handler.handle").unwrap();
    assert_eq!(
        function.params(),
        Vec::<composable_runtime::FunctionParam>::new()
    );
    assert_eq!(function.result(), None);
    assert_eq!(
        function.interface_name().map(|i| i.as_str()),
        Some("modulewise:test/handler@0.1.0")
    );
}

#[tokio::test]
async fn test_multiple_interceptors() {
    let client_wasm = common::client_wasm();
    let interceptor_wasm = common::interceptor_wasm();
    let handler_wasm = common::handler_wasm();

    // Call order: outer first, inner second (inner wraps client directly).
    let toml_content = format!(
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
        client_wasm.display(),
        interceptor_wasm.display(),
        interceptor_wasm.display(),
        handler_wasm.display()
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let graph = common::load_graph_and_assert_ok(&[toml_file.to_path_buf()]);

    // Handler depends on the outermost interceptor, which has taken over "client".
    let handler_index = graph.get_node_index("handler").unwrap();
    let dependencies: Vec<_> = graph.get_dependencies(handler_index).collect();

    assert_eq!(
        dependencies.len(),
        1,
        "The handler should have one dependency"
    );

    let (dep_index, _) = dependencies[0];
    let provider_name =
        if let composable_runtime::composition::graph::Node::Component(def) = &graph[dep_index] {
            &def.name
        } else {
            unreachable!()
        };

    assert_eq!(
        provider_name, "client",
        "Handler should be connected to 'client' (outermost interceptor), but was connected to '{}'",
        provider_name
    );

    // Outermost interceptor ("client") depends on inner interceptor ("_client$1").
    let outer_index = graph.get_node_index("client").unwrap();
    let outer_deps: Vec<_> = graph.get_dependencies(outer_index).collect();
    assert_eq!(outer_deps.len(), 1);

    let (outer_dep_index, _) = outer_deps[0];
    let outer_dep_name = if let composable_runtime::composition::graph::Node::Component(def) =
        &graph[outer_dep_index]
    {
        &def.name
    } else {
        unreachable!()
    };
    assert_eq!(outer_dep_name, "_client$1");

    // Inner interceptor ("_client$1") depends on original ("_client$0").
    let inner_index = graph.get_node_index("_client$1").unwrap();
    let inner_deps: Vec<_> = graph.get_dependencies(inner_index).collect();
    assert_eq!(inner_deps.len(), 1);

    let (inner_dep_index, _) = inner_deps[0];
    let inner_dep_name = if let composable_runtime::composition::graph::Node::Component(def) =
        &graph[inner_dep_index]
    {
        &def.name
    } else {
        unreachable!()
    };
    assert_eq!(inner_dep_name, "_client$0");

    let (component_registry, _capability_registry) =
        common::build_registries_and_assert_ok(&graph).await;
    // Public components: client (outermost interceptor), handler.
    // _client$0 and _client$1 are internal, two templates excluded.
    assert_eq!(component_registry.get_components().count(), 2);
}

/// Build a component `.wasm` test file from WIT text, world name, and a core
/// module in WAT. `wit-component` handles all canonical lifting/lowering and
/// resource/interface wiring automatically.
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
    let mut temp_file = tempfile::Builder::new().suffix(".wasm").tempfile().unwrap();
    std::io::Write::write_all(&mut temp_file, &bytes).unwrap();
    temp_file
}

/// Self-contained `composable:interceptor/advice@0.1.0` component.
/// `before()` returns `proceed([])` (preserving original args).
/// `after(ret)` multiplies any `num-s64(n)` return value by 10 and passes
/// everything else through via `accept(ret)`.
fn advice_wasm() -> tempfile::NamedTempFile {
    let wit = format!(
        "{}\nworld advice-world {{ export advice; }}\n",
        include_str!("../components/interceptor/wit/package.wit")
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
                (i32.store8 (i32.const 128) (i32.const 0)) ;; accept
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

/// Async target component exporting `test:async/math@0.1.0` with
/// `double: async func(n: s32) -> s32`.
fn async_math_wasm() -> common::TestFile {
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
    common::create_wasm_test_file(wat)
}

#[tokio::test]
async fn advice_wraps_async_target_end_to_end() {
    let target_wasm = async_math_wasm();
    let advice = advice_wasm();

    let toml_content = format!(
        r#"
        [component.math]
        uri = "{}"
        interceptors = ["advice"]

        [component.advice]
        uri = "{}"
        "#,
        target_wasm.display(),
        advice.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let runtime = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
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
        .call(
            func,
            vec![composable_runtime::Val::Json(serde_json::json!(3))],
        )
        .await
        .expect("async call");
    assert_eq!(result.unwrap().into_json().unwrap(), serde_json::json!(60));
}

const HANDLES_WIT: &str = r#"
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

/// Resource provider exporting `test:handles/store@0.1.0` with `resource handle`,
/// `[constructor]handle(val: s32)`, and `[method]handle.get() -> s32`.
fn handle_provider_wasm() -> tempfile::NamedTempFile {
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
    component_from_wit(HANDLES_WIT, "provider", core_wat)
}

#[tokio::test]
async fn advice_on_target_exporting_defined_resource_reports_unsupported() {
    let provider = handle_provider_wasm();
    let advice = advice_wasm();

    let toml_content = format!(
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
    let toml_file = common::create_toml_test_file(&toml_content);
    let err = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .err()
        .expect("composable-factory 0.7.0 does not yet support exporting a resource");
    assert!(
        err.to_string()
            .contains("exporting a resource is not supported"),
        "unexpected error: {err:#}"
    );
}

#[tokio::test]
async fn interceptor_factory_component_generates_working_wrapper() {
    let factory_wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("components/lib/interceptor-factory.wasm");
    if !factory_wasm.exists() {
        eprintln!(
            "skipping: {} not built (run components/build.sh)",
            factory_wasm.display()
        );
        return;
    }

    let target_wasm = async_math_wasm();
    let advice = advice_wasm();

    let toml_content = format!(
        r#"
        [component.target]
        uri = "{}"

        [component.advice]
        uri = "{}"

        [component.factory]
        uri = "{}"
        config.wit = "${{wit(target)}}"

        [component.wrapped]
        uri = "factory:factory"
        imports = ["target", "advice"]
        "#,
        target_wasm.display(),
        advice.path().display(),
        factory_wasm.display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let runtime = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .expect("runtime build");

    let mut instance = runtime
        .instantiate("wrapped", None)
        .await
        .expect("instantiate");
    let wrapped = runtime.get_component("wrapped").expect("wrapped component");
    let func = wrapped.functions.get("math.double").expect("math.double");

    // target computes 4 * 2 = 8; advice multiplies by 10 => 80.
    let result = instance
        .call(
            func,
            vec![composable_runtime::Val::Json(serde_json::json!(4))],
        )
        .await
        .expect("call wrapped");
    assert_eq!(result.unwrap().into_json().unwrap(), serde_json::json!(80));
}
