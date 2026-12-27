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
    let graph = common::load_graph_and_assert_ok(&[toml_file.to_path_buf()]).await;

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
    let graph = common::load_graph_and_assert_ok(&[toml_file.to_path_buf()]).await;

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

fn local_interceptor_factory() -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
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

// --- [interceptor.*] by-type integration tests ---

const CALC_WIT: &str = r#"
    package test:calc@0.1.0;

    interface ops {
        compute: func(x: s32) -> s32;
        other: func(x: s32) -> s32;
    }

    world provider {
        export ops;
    }

    world wrapper {
        import ops;
        export ops;
    }

    world configurable-wrapper {
        import wasi:config/store@0.2.0-rc.1;
        import ops;
        export ops;
    }

    interface aux {
        ping: func() -> s32;
    }

    world cap-consumer-both {
        import ops;
        import aux;
        export run: func(x: s32) -> s32;
    }

    world cap-consumer-aux-only {
        import aux;
        export run: func() -> s32;
    }
"#;

const WASI_CONFIG_WIT: &str = r#"
    package wasi:config@0.2.0-rc.1;

    interface store {
        variant error {
            upstream(string),
            io(string),
        }
        get: func(key: string) -> result<option<string>, error>;
        get-all: func() -> result<list<tuple<string, string>>, error>;
    }
"#;

fn component_from_wit_with_deps(
    dep_wit: &str,
    main_wit: &str,
    world_name: &str,
    core_wat: &str,
) -> tempfile::NamedTempFile {
    let mut resolve = wit_parser::Resolve::new();
    let mut group =
        wit_parser::UnresolvedPackageGroup::parse("dep.wit", dep_wit).expect("parse dep WIT");
    resolve.push_group(group).expect("push dep WIT");
    group =
        wit_parser::UnresolvedPackageGroup::parse("main.wit", main_wit).expect("parse main WIT");
    let pkg = resolve.push_group(group).expect("push main WIT");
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
    .expect("embed metadata");
    let bytes = wit_component::ComponentEncoder::default()
        .module(&core)
        .expect("encoder module")
        .validate(true)
        .encode()
        .expect("encode component");

    let file = tempfile::Builder::new()
        .suffix(".wasm")
        .tempfile()
        .expect("tempfile");
    std::fs::write(file.path(), &bytes).expect("write wasm");
    file
}

/// Provider: `compute(x) = x + add_val`, `other(x) = x + 100`.
fn calc_provider_wasm(add_val: i32) -> tempfile::NamedTempFile {
    let core_wat = format!(
        r#"
        (module
            (func (export "test:calc/ops@0.1.0#compute") (param i32) (result i32)
                (i32.add (local.get 0) (i32.const {add_val}))
            )
            (func (export "test:calc/ops@0.1.0#other") (param i32) (result i32)
                (i32.add (local.get 0) (i32.const 100))
            )
        )
        "#
    );
    component_from_wit_with_deps(WASI_CONFIG_WIT, CALC_WIT, "provider", &core_wat)
}

/// Ready wrapper: `compute(x) = inner.compute(x) * mul + add`, `other(x) = inner.other(x)`.
fn calc_wrapper_wasm(mul: i32, add: i32) -> tempfile::NamedTempFile {
    let core_wat = format!(
        r#"
        (module
            (import "test:calc/ops@0.1.0" "compute" (func $inner_compute (param i32) (result i32)))
            (import "test:calc/ops@0.1.0" "other" (func $inner_other (param i32) (result i32)))
            (func (export "test:calc/ops@0.1.0#compute") (param i32) (result i32)
                (i32.add
                    (i32.mul (call $inner_compute (local.get 0)) (i32.const {mul}))
                    (i32.const {add}))
            )
            (func (export "test:calc/ops@0.1.0#other") (param i32) (result i32)
                (call $inner_other (local.get 0))
            )
        )
        "#
    );
    component_from_wit_with_deps(WASI_CONFIG_WIT, CALC_WIT, "wrapper", &core_wat)
}

/// Ready wrapper that reads a single ASCII digit from `wasi:config/store.get("bonus")`
/// and adds it to `inner.compute(x)`.
fn configurable_calc_wrapper_wasm() -> tempfile::NamedTempFile {
    let core_wat = r#"
        (module
            (import "wasi:config/store@0.2.0-rc.1" "get" (func $cfg_get (param i32 i32 i32)))
            (import "test:calc/ops@0.1.0" "compute" (func $inner_compute (param i32) (result i32)))
            (import "test:calc/ops@0.1.0" "other" (func $inner_other (param i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "bonus")
            (global $bump (mut i32) (i32.const 1024))
            (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
                (local $ptr i32)
                (local $mask i32)
                (local.set $mask (i32.sub (local.get 2) (i32.const 1)))
                (local.set $ptr (i32.and (i32.add (global.get $bump) (local.get $mask)) (i32.xor (local.get $mask) (i32.const -1))))
                (global.set $bump (i32.add (local.get $ptr) (local.get 3)))
                (local.get $ptr)
            )
            (func (export "test:calc/ops@0.1.0#compute") (param i32) (result i32)
                (local $base i32)
                (local $str_ptr i32)
                (local $digit i32)
                (local.set $base (call $inner_compute (local.get 0)))
                ;; retptr = 256: result<option<string>, error>
                ;; offset 0: result disc (0 = ok), offset 4: option disc (1 = some), offset 8: ptr, offset 12: len
                (call $cfg_get (i32.const 0) (i32.const 5) (i32.const 256))
                (local.set $digit (i32.const 0))
                (if (i32.and (i32.eqz (i32.load8_u (i32.const 256))) (i32.eq (i32.load8_u (i32.const 260)) (i32.const 1)))
                    (then
                        (local.set $str_ptr (i32.load (i32.const 264)))
                        (local.set $digit (i32.sub (i32.load8_u (local.get $str_ptr)) (i32.const 48)))
                    )
                )
                (i32.add (local.get $base) (local.get $digit))
            )
            (func (export "test:calc/ops@0.1.0#other") (param i32) (result i32)
                (call $inner_other (local.get 0))
            )
        )
    "#;
    component_from_wit_with_deps(WASI_CONFIG_WIT, CALC_WIT, "configurable-wrapper", core_wat)
}

async fn invoke_i32(
    runtime: &composable_runtime::Runtime,
    comp: &str,
    func_key: &str,
    arg: i32,
) -> i32 {
    let mut inst = runtime.instantiate(comp, None).await.expect("instantiate");
    let c = runtime.get_component(comp).expect("component");
    let f = c.functions.get(func_key).expect("function");
    let res = inst
        .call(
            f,
            vec![composable_runtime::Val::Json(serde_json::json!(arg))],
        )
        .await
        .expect("call");
    res.unwrap().into_json().unwrap().as_i64().unwrap() as i32
}

#[tokio::test]
async fn interceptor_by_type_version_free_preserves_labels_and_orders_precedence() {
    let provider = calc_provider_wasm(1); // compute(x) = x + 1
    let prop_inner = calc_wrapper_wasm(2, 0); // * 2
    let ic_low = calc_wrapper_wasm(1, 5); // + 5  (precedence 10 -> inner [interceptor])
    let ic_high = calc_wrapper_wasm(10, 0); // * 10 (precedence 20 -> outermost)
    let other_comp = common::client_wasm(); // exports modulewise:test/client, must NOT match

    let toml_content = format!(
        r#"
        [component.calc]
        uri = "{}"
        interceptors = ["prop-double"]
        labels = {{ domain = "math" }}

        [component.prop-double]
        uri = "{}"

        [component.unrelated]
        uri = "{}"

        [interceptor.times-ten]
        uri = "{}"
        target = "exports contains test:calc/ops"
        precedence = 20

        [interceptor.plus-five]
        uri = "{}"
        target = "exports contains test:calc/ops@0.1.0"
        precedence = 10

        [interceptor.wrong-version]
        uri = "does-not-exist.wasm"
        target = "exports contains test:calc/ops@0.2.0"
        "#,
        provider.path().display(),
        prop_inner.path().display(),
        other_comp.display(),
        ic_high.path().display(),
        ic_low.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);

    // build_graph() reflects the full post-interception topology.
    let graph = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build_graph()
        .await
        .expect("build_graph");
    assert!(graph.get_node_index("_calc$0").is_some());
    assert!(graph.get_node_index("_calc$1").is_some());
    assert!(graph.get_node_index("_calc$2").is_some());
    assert!(graph.get_node_index("calc").is_some());
    assert!(graph.get_node_index("_unrelated$0").is_none());

    let runtime = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .expect("runtime build");

    // Labels from the original component survive name takeover on the outermost node.
    let calc_meta = &runtime.get_component("calc").expect("calc").metadata;
    assert_eq!(
        calc_meta.labels.get("domain").map(String::as_str),
        Some("math")
    );

    // Call chain (inner -> outer): provider(3) = 4 -> prop-double = 8 -> plus-five = 13 -> times-ten = 130.
    assert_eq!(invoke_i32(&runtime, "calc", "ops.compute", 3).await, 130);
}

#[tokio::test]
async fn interceptor_config_is_injected_into_ready_interceptor() {
    let provider = calc_provider_wasm(10); // x + 10
    let wrapper = configurable_calc_wrapper_wasm();

    let toml_content = format!(
        r#"
        [component.calc]
        uri = "{}"

        [interceptor.add-bonus]
        uri = "{}"
        target = "exports contains test:calc/ops"
        config.bonus = "7"
        "#,
        provider.path().display(),
        wrapper.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let runtime = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .expect("runtime build");

    // provider(5) = 15, + bonus 7 = 22
    assert_eq!(invoke_i32(&runtime, "calc", "ops.compute", 5).await, 22);
}

#[tokio::test]
async fn patterns_on_ready_interceptor_is_rejected() {
    let provider = calc_provider_wasm(1);
    let wrapper = calc_wrapper_wasm(2, 0);

    let toml_content = format!(
        r#"
        [component.calc]
        uri = "{}"

        [interceptor.bad]
        uri = "{}"
        target = "exports contains test:calc/ops"
        patterns = ["*compute"]
        "#,
        provider.path().display(),
        wrapper.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let err = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .err()
        .expect("patterns on ready interceptor must fail");
    assert!(
        err.to_string()
            .contains("only supported for advice interceptors"),
        "{err:#}"
    );
}

#[tokio::test]
async fn interceptor_targeting_own_dependency_closure_is_rejected() {
    let provider = calc_provider_wasm(1);
    let wrapper = calc_wrapper_wasm(2, 0);

    let toml_content = format!(
        r#"
        [component.dep]
        uri = "{}"

        [interceptor.self-loop]
        uri = "{}"
        target = "name=dep"
        imports = ["dep"]
        "#,
        provider.path().display(),
        wrapper.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let err = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .err()
        .expect("targeting own dependency closure must fail");
    assert!(
        err.to_string().contains("own dependency closure"),
        "{err:#}"
    );
}

#[tokio::test]
async fn interceptor_matches_internal_handler_generated_component() {
    use composable_runtime::{
        CategoryClaim, ComponentDefinition, ConfigHandler, Definition, GenericDefinition,
    };
    use std::collections::HashMap;

    struct SyntheticHandler {
        provider_uri: String,
    }

    impl ConfigHandler for SyntheticHandler {
        fn claimed_categories(&self) -> Vec<CategoryClaim> {
            vec![CategoryClaim::all("thing")]
        }
        fn handle_definition(&mut self, def: GenericDefinition) -> anyhow::Result<Vec<Definition>> {
            Ok(vec![
                Definition::Component(ComponentDefinition {
                    name: format!("_{}-inner", def.name),
                    uri: self.provider_uri.clone(),
                    scope: "any".to_string(),
                    imports: Vec::new(),
                    interceptors: Vec::new(),
                    config: HashMap::new(),
                    labels: HashMap::new(),
                }),
                Definition::Component(ComponentDefinition {
                    name: def.name.clone(),
                    uri: self.provider_uri.clone(),
                    scope: "any".to_string(),
                    imports: Vec::new(),
                    interceptors: Vec::new(),
                    config: HashMap::new(),
                    labels: HashMap::new(),
                }),
            ])
        }
    }

    let provider = calc_provider_wasm(1);
    let wrapper = calc_wrapper_wasm(3, 0);

    let toml_content = format!(
        r#"
        [thing.demo]

        [interceptor.wrap-ops]
        uri = "{}"
        target = "exports contains test:calc/ops"
        "#,
        wrapper.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let graph = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .with_config_handler(Box::new(SyntheticHandler {
            provider_uri: provider.path().display().to_string(),
        }))
        .build_graph()
        .await
        .expect("build_graph");

    // Both the public `demo` and internal `_demo-inner` were intercepted.
    assert!(graph.get_node_index("_demo$0").is_some());
    assert!(graph.get_node_index("__demo-inner$0").is_some());
    assert!(graph.get_node_index("_demo-inner").is_some());
}

#[tokio::test]
async fn interceptor_matches_factory_generated_component() {
    let Some(factory_wasm) = local_interceptor_factory() else {
        return;
    };
    let provider = calc_provider_wasm(2); // compute(x) = x + 2
    let advice = advice_wasm();
    let wrapper = calc_wrapper_wasm(5, 0); // * 5

    // `generated` is produced by `factory:fac` (using interceptor-factory to emit
    // a component exporting test:calc/ops@0.1.0), and `[interceptor.scale]` selects
    // `name=generated,exports contains test:calc/ops`, matching only after
    // materialization runs the factory and types its output.
    let toml_content = format!(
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

        [interceptor.scale]
        uri = "{}"
        target = "name=generated,exports contains test:calc/ops"
        "#,
        provider.path().display(),
        advice.path().display(),
        factory_wasm.display(),
        wrapper.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let runtime = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .expect("runtime build");

    // base(3) = 5 -> advice multiplies num-s64 by 10 = 50 -> scale * 5 = 250.
    assert_eq!(
        invoke_i32(&runtime, "generated", "ops.compute", 3).await,
        250
    );
}

#[tokio::test]
async fn capability_interception_wraps_matching_interface_and_bypasses_other_interface() {
    use composable_runtime::{ComponentState, HostCapability};
    use serde::Deserialize;
    use wasmtime::component::Linker;

    #[derive(Default, Deserialize)]
    struct MultiIfaceCap;

    impl HostCapability for MultiIfaceCap {
        fn interfaces(&self) -> Vec<String> {
            vec![
                "test:calc/ops@0.1.0".to_string(),
                "test:calc/aux@0.1.0".to_string(),
            ]
        }

        fn link(&self, linker: &mut Linker<ComponentState>) -> wasmtime::Result<()> {
            let mut ops = linker.instance("test:calc/ops@0.1.0")?;
            ops.func_wrap("compute", |_store, (x,): (i32,)| Ok((x + 1,)))?;
            ops.func_wrap("other", |_store, (x,): (i32,)| Ok((x + 100,)))?;
            let mut aux = linker.instance("test:calc/aux@0.1.0")?;
            aux.func_wrap("ping", |_store, ()| Ok((42i32,)))?;
            Ok(())
        }
    }

    let both_wat = r#"
        (module
            (import "test:calc/ops@0.1.0" "compute" (func $compute (param i32) (result i32)))
            (import "test:calc/aux@0.1.0" "ping" (func $ping (result i32)))
            (func (export "run") (param i32) (result i32)
                (i32.add (call $compute (local.get 0)) (call $ping))
            )
        )
    "#;
    let aux_only_wat = r#"
        (module
            (import "test:calc/aux@0.1.0" "ping" (func $ping (result i32)))
            (func (export "run") (result i32)
                (call $ping)
            )
        )
    "#;
    let both_wasm =
        component_from_wit_with_deps(WASI_CONFIG_WIT, CALC_WIT, "cap-consumer-both", both_wat);
    let aux_only_wasm = component_from_wit_with_deps(
        WASI_CONFIG_WIT,
        CALC_WIT,
        "cap-consumer-aux-only",
        aux_only_wat,
    );
    let ops_wrapper = calc_wrapper_wasm(10, 0); // multiplies host ops.compute by 10

    let toml_content = format!(
        r#"
        [capability.calc-cap]
        type = "multi-calc"
        labels = {{ tier = "core" }}

        [component.uses-both]
        uri = "{}"
        imports = ["calc-cap"]

        [component.uses-aux-only]
        uri = "{}"
        imports = ["calc-cap"]

        [interceptor.wrap-cap-ops]
        uri = "{}"
        target = "type=multi-calc,labels.tier=core,exports contains test:calc/ops"
        "#,
        both_wasm.path().display(),
        aux_only_wasm.path().display(),
        ops_wrapper.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);

    // Check graph topology: capability renamed to `_calc-cap$0`, interceptor took `calc-cap`,
    // `uses-both` imports `calc-cap`, and `uses-aux-only` bypassed straight to `_calc-cap$0`.
    let graph = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .with_capability::<MultiIfaceCap>("multi-calc")
        .build_graph()
        .await
        .expect("build_graph");
    assert!(graph.get_node_index("_calc-cap$0").is_some());
    assert!(graph.get_node_index("calc-cap").is_some());
    assert_eq!(
        common::get_component_definition(&graph, "uses-both").imports,
        vec!["calc-cap"]
    );
    assert_eq!(
        common::get_component_definition(&graph, "uses-aux-only").imports,
        vec!["_calc-cap$0"]
    );

    let runtime = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .with_capability::<MultiIfaceCap>("multi-calc")
        .build()
        .await
        .expect("runtime build");

    // uses-both: host ops.compute(3) = 4 -> interceptor * 10 = 40, + host aux.ping() 42 = 82.
    assert_eq!(invoke_i32(&runtime, "uses-both", "run", 3).await, 82);

    // uses-aux-only: bypasses unused ops interceptor and gets host aux.ping() = 42.
    let mut inst = runtime
        .instantiate("uses-aux-only", None)
        .await
        .expect("instantiate aux-only");
    let c = runtime.get_component("uses-aux-only").unwrap();
    let f = c.functions.get("run").unwrap();
    let res = inst.call(f, vec![]).await.expect("call aux-only");
    assert_eq!(res.unwrap().into_json().unwrap(), serde_json::json!(42));
}

#[tokio::test]
async fn advice_interceptor_targeting_capability_is_rejected() {
    let advice = advice_wasm();
    let client = common::client_wasm();

    let toml_content = format!(
        r#"
        [capability.http]
        type = "wasi:http"

        [component.c]
        uri = "{}"

        [interceptor.bad-cap-advice]
        uri = "{}"
        target = "exports contains wasi:http/client"
        "#,
        client.display(),
        advice.path().display(),
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    let err = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .err()
        .expect("advice on capability must fail");
    assert!(
        err.to_string()
            .contains("Advice interceptor 'bad-cap-advice' cannot target capability 'http'"),
        "{err:#}"
    );
}
