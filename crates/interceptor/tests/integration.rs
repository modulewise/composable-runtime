use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use wit_parser::{Resolve, WorldId, WorldItem};

// ============================================================
// Test helpers
// ============================================================

fn project_advice_wit() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../components/interceptor/wit/package.wit")
}

fn wit_dir(package_wit: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let wit = dir.path().join("wit");
    let deps = wit.join("deps").join("composable-interceptor-0.1.0");
    fs::create_dir_all(&deps).unwrap();

    fs::write(wit.join("package.wit"), package_wit).unwrap();
    fs::copy(project_advice_wit(), deps.join("package.wit")).unwrap();

    dir
}

fn wit_path(dir: &TempDir) -> PathBuf {
    dir.path().join("wit")
}

struct DecodedInterceptor {
    resolve: Resolve,
    world_id: WorldId,
}

impl DecodedInterceptor {
    fn from_bytes(bytes: &[u8]) -> Self {
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
            .validate_all(bytes)
            .expect("generated component should be valid");

        let decoded = wit_parser::decoding::decode(bytes).expect("should decode as component");
        match decoded {
            wit_parser::decoding::DecodedWasm::Component(resolve, world_id) => {
                Self { resolve, world_id }
            }
            _ => panic!("expected a component, got a WIT package"),
        }
    }

    fn world(&self) -> &wit_parser::World {
        &self.resolve.worlds[self.world_id]
    }

    fn import_names(&self) -> HashSet<String> {
        self.world()
            .imports
            .iter()
            .map(|(key, _)| self.world_key_name(key))
            .collect()
    }

    fn export_names(&self) -> HashSet<String> {
        self.world()
            .exports
            .iter()
            .map(|(key, _)| self.world_key_name(key))
            .collect()
    }

    fn exported_interface_funcs(&self, interface_export_name: &str) -> HashSet<String> {
        for (key, item) in &self.world().exports {
            if self.world_key_name(key) == interface_export_name
                && let WorldItem::Interface { id, .. } = item
            {
                return self.resolve.interfaces[*id]
                    .functions
                    .keys()
                    .cloned()
                    .collect();
            }
        }
        panic!("no exported interface named '{interface_export_name}'");
    }

    fn exported_interface_func(
        &self,
        interface_export_name: &str,
        func: &str,
    ) -> &wit_parser::Function {
        for (key, item) in &self.world().exports {
            if self.world_key_name(key) == interface_export_name
                && let WorldItem::Interface { id, .. } = item
            {
                return self.resolve.interfaces[*id]
                    .functions
                    .get(func)
                    .unwrap_or_else(|| {
                        panic!("no function '{func}' in '{interface_export_name}'")
                    });
            }
        }
        panic!("no exported interface named '{interface_export_name}'");
    }

    fn exported_interface_types(&self, interface_export_name: &str) -> HashSet<String> {
        for (key, item) in &self.world().exports {
            if self.world_key_name(key) == interface_export_name
                && let WorldItem::Interface { id, .. } = item
            {
                return self.resolve.interfaces[*id].types.keys().cloned().collect();
            }
        }
        panic!("no exported interface named '{interface_export_name}'");
    }

    fn direct_export_func_names(&self) -> HashSet<String> {
        self.world()
            .exports
            .iter()
            .filter_map(|(_key, item)| match item {
                WorldItem::Function(f) => Some(f.name.clone()),
                _ => None,
            })
            .collect()
    }

    fn world_key_name(&self, key: &wit_parser::WorldKey) -> String {
        match key {
            wit_parser::WorldKey::Name(n) => n.clone(),
            wit_parser::WorldKey::Interface(id) => {
                let iface = &self.resolve.interfaces[*id];
                let pkg = iface.package.map(|p| &self.resolve.packages[p].name);
                match (pkg, &iface.name) {
                    (Some(pkg), Some(name)) => {
                        let version = pkg
                            .version
                            .as_ref()
                            .map(|v| format!("@{v}"))
                            .unwrap_or_default();
                        format!("{}:{}/{}{}", pkg.namespace, pkg.name, name, version)
                    }
                    (None, Some(name)) => name.clone(),
                    _ => format!("{:?}", id),
                }
            }
        }
    }
}

fn build_and_decode(package_wit: &str, world: &str, patterns: &[&str]) -> DecodedInterceptor {
    let dir = wit_dir(package_wit);
    let bytes = composable_interceptor::create_from_wit(&wit_path(&dir), world, patterns).unwrap();
    DecodedInterceptor::from_bytes(&bytes)
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

// ============================================================
// Cases 1-3: Single interface
// ============================================================

#[test]
fn single_interface_with_primitive_params() {
    let d = build_and_decode(
        r#"
        package test:single@0.1.0;
        interface math {
            add: func(a: s32, b: s32) -> s32;
        }
        world target {
            export math;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.export_names(), set(&["test:single/math@0.1.0"]));
    assert_eq!(
        d.exported_interface_funcs("test:single/math@0.1.0"),
        set(&["add"])
    );
    assert!(d.import_names().contains("test:single/math@0.1.0"));
    assert!(
        d.import_names()
            .contains("composable:interceptor/advice@0.1.0")
    );
    assert!(
        d.import_names()
            .contains("composable:interceptor/types@0.1.0")
    );
}

#[test]
fn interface_with_string_params() {
    let d = build_and_decode(
        r#"
        package test:strings@0.1.0;
        interface greeter {
            greet: func(name: string) -> string;
        }
        world target {
            export greeter;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.export_names(), set(&["test:strings/greeter@0.1.0"]));
    assert_eq!(
        d.exported_interface_funcs("test:strings/greeter@0.1.0"),
        set(&["greet"])
    );
}

#[test]
fn interface_with_multiple_functions() {
    let d = build_and_decode(
        r#"
        package test:multi@0.1.0;
        interface ops {
            add: func(a: s32, b: s32) -> s32;
            negate: func(x: s32) -> s32;
            name: func() -> string;
        }
        world target {
            export ops;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(
        d.exported_interface_funcs("test:multi/ops@0.1.0"),
        set(&["add", "negate", "name"])
    );
}

// ============================================================
// Cases 4-5: Direct function exports
// ============================================================

#[test]
fn direct_function_exports() {
    let d = build_and_decode(
        r#"
        package test:direct@0.1.0;
        world target {
            export add: func(a: s32, b: s32) -> s32;
            export subtract: func(a: s32, b: s32) -> s32;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.direct_export_func_names(), set(&["add", "subtract"]));
    assert!(d.import_names().contains("add"));
    assert!(d.import_names().contains("subtract"));
}

#[test]
fn mixed_interface_and_direct_exports() {
    let d = build_and_decode(
        r#"
        package test:mixed@0.1.0;
        interface math {
            add: func(a: s32, b: s32) -> s32;
        }
        world target {
            export math;
            export double: func(x: s32) -> s32;
        }
        "#,
        "target",
        &[],
    );

    assert!(d.export_names().contains("test:mixed/math@0.1.0"));
    assert_eq!(d.direct_export_func_names(), set(&["double"]));
}

// ============================================================
// Cases 6-8c: Type imports and world-level foreign types/resources
// ============================================================

#[test]
fn record_params_with_use_types() {
    let d = build_and_decode(
        r#"
        package test:records@0.1.0;
        interface types {
            record point {
                x: f32,
                y: f32,
            }
        }
        interface geometry {
            use types.{point};
            magnitude: func(p: point) -> f32;
            distance: func(a: point, b: point) -> f64;
        }
        world target {
            export geometry;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.export_names(), set(&["test:records/geometry@0.1.0"]));
    assert_eq!(
        d.exported_interface_funcs("test:records/geometry@0.1.0"),
        set(&["magnitude", "distance"])
    );
    assert!(d.import_names().contains("test:records/types@0.1.0"));
    assert!(
        d.exported_interface_types("test:records/geometry@0.1.0")
            .contains("point"),
        "geometry export must include the `point` type from `use types.{{point}}`"
    );
}

#[test]
fn multiple_interfaces_with_shared_types() {
    let d = build_and_decode(
        r#"
        package test:multi-iface@0.1.0;
        interface types {
            record point {
                x: f32,
                y: f32,
            }
        }
        interface geometry {
            use types.{point};
            magnitude: func(p: point) -> f32;
            distance: func(a: point, b: point) -> f64;
        }
        interface transform {
            use types.{point};
            translate: func(p: point, dx: f32, dy: f32) -> point;
            scale: func(p: point, factor: f64) -> point;
        }
        world target {
            export geometry;
            export transform;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(
        d.export_names(),
        set(&[
            "test:multi-iface/geometry@0.1.0",
            "test:multi-iface/transform@0.1.0"
        ])
    );
    assert_eq!(
        d.exported_interface_funcs("test:multi-iface/geometry@0.1.0"),
        set(&["magnitude", "distance"])
    );
    assert_eq!(
        d.exported_interface_funcs("test:multi-iface/transform@0.1.0"),
        set(&["translate", "scale"])
    );
    assert!(
        d.exported_interface_types("test:multi-iface/geometry@0.1.0")
            .contains("point")
    );
    assert!(
        d.exported_interface_types("test:multi-iface/transform@0.1.0")
            .contains("point")
    );
    assert!(d.import_names().contains("test:multi-iface/types@0.1.0"));
}

#[test]
fn direct_function_using_foreign_type() {
    let d = build_and_decode(
        r#"
        package test:direct-types@0.1.0;
        interface types {
            record point {
                x: f32,
                y: f32,
            }
        }
        world target {
            use types.{point};
            export translate: func(p: point, dx: f32, dy: f32) -> point;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.direct_export_func_names(), set(&["translate"]));
    assert!(d.import_names().contains("test:direct-types/types@0.1.0"));
}

#[test]
fn direct_function_using_nested_foreign_type() {
    let d = build_and_decode(
        r#"
        package test:dnested@0.1.0;
        interface types {
            record thing { n: u32 }
        }
        world target {
            use types.{thing};
            export make: func() -> list<thing>;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.direct_export_func_names(), set(&["make"]));
    assert!(d.import_names().contains("test:dnested/types@0.1.0"));
}

#[test]
fn direct_function_using_world_level_resource() {
    let d = build_and_decode(
        r#"
        package test:dwlres@0.1.0;
        interface res {
            resource handle;
        }
        world target {
            use res.{handle};
            export make: func() -> handle;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.direct_export_func_names(), set(&["make"]));
    assert!(d.import_names().contains("test:dwlres/res@0.1.0"));
}

// ============================================================
// Cases 9-10: Void and list params
// ============================================================

#[test]
fn void_function() {
    let d = build_and_decode(
        r#"
        package test:void@0.1.0;
        interface actions {
            reset: func();
            set-value: func(v: u32);
        }
        world target {
            export actions;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(
        d.exported_interface_funcs("test:void/actions@0.1.0"),
        set(&["reset", "set-value"])
    );
}

#[test]
fn list_params() {
    let d = build_and_decode(
        r#"
        package test:lists@0.1.0;
        interface data {
            sum: func(values: list<s32>) -> s64;
        }
        world target {
            export data;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(
        d.exported_interface_funcs("test:lists/data@0.1.0"),
        set(&["sum"])
    );
}

// ============================================================
// Cases 11-14: Pattern matching / selective interception
// ============================================================

#[test]
fn pattern_intercepts_one_function() {
    let d = build_and_decode(
        r#"
        package test:pattern@0.1.0;
        interface ops {
            add: func(a: s32, b: s32) -> s32;
            sub: func(a: s32, b: s32) -> s32;
        }
        world target {
            export ops;
        }
        "#,
        "target",
        &["add"],
    );

    assert_eq!(
        d.exported_interface_funcs("test:pattern/ops@0.1.0"),
        set(&["add", "sub"])
    );
    assert!(
        d.import_names()
            .contains("composable:interceptor/advice@0.1.0")
    );
}

#[test]
fn pattern_intercepts_by_interface() {
    let d = build_and_decode(
        r#"
        package test:iface-pattern@0.1.0;
        interface alpha {
            run: func() -> u32;
        }
        interface beta {
            run: func() -> u32;
        }
        world target {
            export alpha;
            export beta;
        }
        "#,
        "target",
        &["test:iface-pattern/alpha"],
    );

    assert!(d.export_names().contains("test:iface-pattern/alpha@0.1.0"));
    assert!(d.export_names().contains("test:iface-pattern/beta@0.1.0"));
    assert_eq!(
        d.exported_interface_funcs("test:iface-pattern/alpha@0.1.0"),
        set(&["run"])
    );
    assert_eq!(
        d.exported_interface_funcs("test:iface-pattern/beta@0.1.0"),
        set(&["run"])
    );
}

#[test]
fn pattern_glob_on_function_name() {
    let d = build_and_decode(
        r#"
        package test:glob@0.1.0;
        interface svc {
            get-name: func() -> string;
            get-age: func() -> u32;
            set-name: func(n: string);
        }
        world target {
            export svc;
        }
        "#,
        "target",
        &["get-*"],
    );

    assert_eq!(
        d.exported_interface_funcs("test:glob/svc@0.1.0"),
        set(&["get-name", "get-age", "set-name"])
    );
}

#[test]
fn pattern_direct_function_selective() {
    let d = build_and_decode(
        r#"
        package test:direct-pat@0.1.0;
        world target {
            export add: func(a: s32, b: s32) -> s32;
            export sub: func(a: s32, b: s32) -> s32;
            export mul: func(a: s32, b: s32) -> s32;
        }
        "#,
        "target",
        &["add", "mul"],
    );

    assert_eq!(d.direct_export_func_names(), set(&["add", "sub", "mul"]));
}

// ============================================================
// Cases 15-16: Error cases
// ============================================================

#[test]
fn no_exports_errors() {
    let dir = wit_dir(
        r#"
        package test:empty@0.1.0;
        world target {
        }
        "#,
    );
    let err = composable_interceptor::create_from_wit(&wit_path(&dir), "target", &[]).unwrap_err();
    assert!(
        err.to_string().contains("No exports"),
        "expected 'No exports' error, got: {err}"
    );
}

#[test]
fn bad_world_name_errors() {
    let dir = wit_dir(
        r#"
        package test:badworld@0.1.0;
        world target {
            export add: func(a: s32, b: s32) -> s32;
        }
        "#,
    );
    let err =
        composable_interceptor::create_from_wit(&wit_path(&dir), "nonexistent", &[]).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("nonexistent") || msg.contains("world"),
        "expected error about missing world, got: {msg}"
    );
}

// ============================================================
// Cases 17-18: create_from_component (WAT => bytes path)
// ============================================================

#[test]
fn from_component_simple_interface() {
    let component_bytes = wat::parse_str(
        r#"
        (component
            (core module $m
                (func (export "add") (param i32 i32) (result i32)
                    local.get 0 local.get 1 i32.add
                )
            )
            (core instance $i (instantiate $m))
            (func $add (param "a" s32) (param "b" s32) (result s32)
                (canon lift (core func $i "add"))
            )
            (instance $math (export "add" (func $add)))
            (export "test:calc/math@0.1.0" (instance $math))
        )
        "#,
    )
    .unwrap();
    let bytes = composable_interceptor::create_from_component(&component_bytes, &[]).unwrap();
    let d = DecodedInterceptor::from_bytes(&bytes);

    assert!(d.export_names().contains("test:calc/math@0.1.0"));
    assert_eq!(
        d.exported_interface_funcs("test:calc/math@0.1.0"),
        set(&["add"])
    );
    assert!(d.import_names().contains("test:calc/math@0.1.0"));
    assert!(
        d.import_names()
            .contains("composable:interceptor/advice@0.1.0")
    );
}

#[test]
fn from_component_direct_export() {
    let component_bytes = wat::parse_str(
        r#"
        (component
            (core module $m
                (func (export "add") (param i32 i32) (result i32)
                    local.get 0 local.get 1 i32.add
                )
            )
            (core instance $i (instantiate $m))
            (func $add (param "a" s32) (param "b" s32) (result s32)
                (canon lift (core func $i "add"))
            )
            (export "add" (func $add))
        )
        "#,
    )
    .unwrap();
    let bytes = composable_interceptor::create_from_component(&component_bytes, &[]).unwrap();
    let d = DecodedInterceptor::from_bytes(&bytes);

    assert_eq!(d.direct_export_func_names(), set(&["add"]));
    assert!(d.import_names().contains("add"));
    assert!(
        d.import_names()
            .contains("composable:interceptor/advice@0.1.0")
    );
}

// ============================================================
// Cases 19-20: Chained use types and owned record types
// ============================================================

#[test]
fn chained_use_types_across_type_providers() {
    let d = build_and_decode(
        r#"
        package test:chained@0.1.0;
        interface primitives {
            record point {
                x: f32,
                y: f32,
            }
        }
        interface shapes {
            use primitives.{point};
            record line {
                start: point,
                end: point,
            }
        }
        interface drawing {
            use shapes.{line};
            draw: func(l: line) -> bool;
        }
        world target {
            export drawing;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.export_names(), set(&["test:chained/drawing@0.1.0"]));
    assert_eq!(
        d.exported_interface_funcs("test:chained/drawing@0.1.0"),
        set(&["draw"])
    );
    assert!(d.import_names().contains("test:chained/shapes@0.1.0"));
    assert!(d.import_names().contains("test:chained/primitives@0.1.0"));
}

#[test]
fn interface_with_owned_record_type() {
    let d = build_and_decode(
        r#"
        package test:owned@0.1.0;
        interface flights {
            record flight {
                id: string,
                airline: string,
                origin: string,
                destination: string,
            }
            get-flights: func() -> list<flight>;
            get-flight-by-id: func(id: string) -> option<flight>;
        }
        world target {
            export flights;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.export_names(), set(&["test:owned/flights@0.1.0"]));
    assert_eq!(
        d.exported_interface_funcs("test:owned/flights@0.1.0"),
        set(&["get-flights", "get-flight-by-id"])
    );
    assert!(
        d.exported_interface_types("test:owned/flights@0.1.0")
            .contains("flight"),
    );
}

// ============================================================
// Cases 21-24: Async functions (single-flat, multi-flat, indirect, mixed)
// ============================================================

#[test]
fn async_function_single_flat_result() {
    let d = build_and_decode(
        r#"
        package test:asyncsingle@0.1.0;
        interface svc {
            ping: async func(n: s32) -> s32;
        }
        world target {
            export svc;
        }
        "#,
        "target",
        &[],
    );

    assert_eq!(d.export_names(), set(&["test:asyncsingle/svc@0.1.0"]));
    assert!(
        d.exported_interface_func("test:asyncsingle/svc@0.1.0", "ping")
            .kind
            .is_async()
    );
}

#[test]
fn async_function_multi_flat_result() {
    let d = build_and_decode(
        r#"
        package test:asyncmulti@0.1.0;
        interface svc {
            record pt { x: s32, y: s32, z: s32 }
            make: async func(n: s32) -> pt;
        }
        world target {
            export svc;
        }
        "#,
        "target",
        &[],
    );

    assert!(
        d.exported_interface_func("test:asyncmulti/svc@0.1.0", "make")
            .kind
            .is_async()
    );
    assert!(
        d.exported_interface_types("test:asyncmulti/svc@0.1.0")
            .contains("pt")
    );
}

#[test]
fn async_function_indirect_result() {
    let d = build_and_decode(
        r#"
        package test:asyncbig@0.1.0;
        interface svc {
            record big {
                a: s32, b: s32, c: s32, d: s32, e: s32, f: s32,
                g: s32, h: s32, i: s32, j: s32, k: s32, l: s32,
                m: s32, n: s32, o: s32, p: s32, q: s32, r: s32,
            }
            get: async func() -> big;
        }
        world target {
            export svc;
        }
        "#,
        "target",
        &[],
    );

    assert!(
        d.exported_interface_func("test:asyncbig/svc@0.1.0", "get")
            .kind
            .is_async()
    );
}

#[test]
fn mixed_sync_and_async_functions() {
    let d = build_and_decode(
        r#"
        package test:asyncmixed@0.1.0;
        interface svc {
            inc: func(n: s32) -> s32;
            dec: async func(n: s32) -> s32;
        }
        world target {
            export svc;
        }
        "#,
        "target",
        &[],
    );

    assert!(
        !d.exported_interface_func("test:asyncmixed/svc@0.1.0", "inc")
            .kind
            .is_async()
    );
    assert!(
        d.exported_interface_func("test:asyncmixed/svc@0.1.0", "dec")
            .kind
            .is_async()
    );
}

#[test]
fn build_from_wit_text_defaults_to_root_world() {
    let wit = r#"
        package root:component;
        interface greeter {
            greet: func(name: string) -> string;
        }
        world root {
            export greeter;
        }
    "#;
    let bytes = composable_interceptor::build(wit.to_string(), None, None).unwrap();
    let d = DecodedInterceptor::from_bytes(&bytes);
    assert!(d.export_names().contains("root:component/greeter"));
    assert!(
        d.import_names()
            .contains("composable:interceptor/advice@0.1.0")
    );
}

// ============================================================
// Runtime execution tests: full advice protocol parity
// ============================================================

mod protocol_execution {
    use std::sync::{Arc, Mutex};
    use wasmtime::component::{Component, Linker, Resource, Val};
    use wasmtime::{Config, Engine, Store};

    wasmtime::component::bindgen!({
        path: "wit",
        inline: r#"
            package test:host;
            world host {
                import composable:interceptor/advice@0.1.0;
            }
        "#,
        world: "host",
        imports: { default: trappable },
    });

    // The `composable:interceptor/advice@0.1.0` is linked directly from host
    // functions using a minimal mock advice driver to enable testing of every
    // action variant (`proceed` with modified args, `accept` with modified
    // return, `repeat` loop, `skip`, `before::error`, `after::error`, and
    // complex types) without compiling separate wasm advice crates.

    use composable::interceptor::advice::{AfterAction, BeforeAction, Host, HostInvocation};
    use composable::interceptor::types::{Arg, Value};

    #[derive(Clone)]
    enum AdviceMode {
        /// Multiply first s32 arg by 10 in before(); add 1 to s32 return in after().
        ModifyArgsAndReturn,
        /// Skip the target and return 999 directly.
        SkipWith(i64),
        /// Trap from before().
        BeforeError,
        /// Trap from after().
        AfterError,
        /// Repeat until return value >= 10, incrementing first arg by 1 each retry.
        RepeatUntil(i64),
        /// Uppercase string arg in before() and append "!" in after().
        ModifyString,
        /// Inspect complex arg/return and accept(none); target's real record must pass through.
        PassComplex,
    }

    struct InvocationState {
        args: Vec<Arg>,
    }

    type ObservedArgs = Arc<Mutex<Vec<Vec<(String, String)>>>>;

    struct HostState {
        mode: AdviceMode,
        invocations: Vec<Option<InvocationState>>,
        target_calls: Arc<Mutex<Vec<String>>>,
        observed_args: ObservedArgs,
    }

    impl HostState {
        fn new(mode: AdviceMode) -> Self {
            Self {
                mode,
                invocations: Vec::new(),
                target_calls: Arc::new(Mutex::new(Vec::new())),
                observed_args: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl composable::interceptor::types::Host for HostState {}

    impl Host for HostState {}

    impl HostInvocation for HostState {
        fn new(
            &mut self,
            _function_name: String,
            args: Vec<Arg>,
        ) -> wasmtime::Result<Resource<composable::interceptor::advice::Invocation>> {
            self.observed_args.lock().unwrap().push(
                args.iter()
                    .map(|a| (a.name.clone(), a.type_name.clone()))
                    .collect(),
            );
            let rep = self.invocations.len() as u32;
            self.invocations.push(Some(InvocationState { args }));
            Ok(Resource::new_own(rep))
        }

        fn before(
            &mut self,
            self_: Resource<composable::interceptor::advice::Invocation>,
        ) -> wasmtime::Result<BeforeAction> {
            let args = self.invocations[self_.rep() as usize]
                .as_ref()
                .unwrap()
                .args
                .clone();
            Ok(match &self.mode {
                AdviceMode::ModifyArgsAndReturn => {
                    let mut modified = args;
                    if let Some(first) = modified.first_mut()
                        && let Value::NumS64(n) = first.value
                    {
                        first.value = Value::NumS64(n * 10);
                    }
                    BeforeAction::Proceed(modified)
                }
                AdviceMode::SkipWith(v) => BeforeAction::Skip(Some(Value::NumS64(*v))),
                AdviceMode::BeforeError => BeforeAction::Error("blocked".into()),
                AdviceMode::ModifyString => {
                    let mut modified = args;
                    if let Some(first) = modified.first_mut()
                        && let Value::Str(ref s) = first.value
                    {
                        first.value = Value::Str(s.to_uppercase());
                    }
                    BeforeAction::Proceed(modified)
                }
                AdviceMode::AfterError | AdviceMode::RepeatUntil(_) | AdviceMode::PassComplex => {
                    BeforeAction::Proceed(args)
                }
            })
        }

        fn after(
            &mut self,
            self_: Resource<composable::interceptor::advice::Invocation>,
            ret: Option<Value>,
        ) -> wasmtime::Result<AfterAction> {
            let args = self.invocations[self_.rep() as usize]
                .as_ref()
                .unwrap()
                .args
                .clone();
            Ok(match &self.mode {
                AdviceMode::ModifyArgsAndReturn => match ret {
                    Some(Value::NumS64(n)) => AfterAction::Accept(Some(Value::NumS64(n + 1))),
                    other => AfterAction::Accept(other),
                },
                AdviceMode::AfterError => AfterAction::Error("rejected".into()),
                AdviceMode::RepeatUntil(threshold) => match ret {
                    Some(Value::NumS64(n)) if n < *threshold => {
                        let mut next_args = args;
                        if let Some(first) = next_args.first_mut()
                            && let Value::NumS64(a) = first.value
                        {
                            first.value = Value::NumS64(a + 1);
                        }
                        AfterAction::Repeat(next_args)
                    }
                    other => AfterAction::Accept(other),
                },
                AdviceMode::ModifyString => match ret {
                    Some(Value::Str(s)) => AfterAction::Accept(Some(Value::Str(format!("{s}!")))),
                    other => AfterAction::Accept(other),
                },
                AdviceMode::PassComplex => AfterAction::Accept(None),
                AdviceMode::SkipWith(_) | AdviceMode::BeforeError => {
                    unreachable!("after should not run when skipped or errored")
                }
            })
        }

        fn drop(
            &mut self,
            rep: Resource<composable::interceptor::advice::Invocation>,
        ) -> wasmtime::Result<()> {
            self.invocations[rep.rep() as usize] = None;
            Ok(())
        }
    }

    fn engine() -> Engine {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        config.wasm_component_model_async_stackful(true);
        Engine::new(&config).unwrap()
    }

    fn build_and_run_add(mode: AdviceMode, a: i32, b: i32) -> (wasmtime::Result<i32>, usize) {
        let wit = r#"
            package test:math@0.1.0;
            interface ops {
                add: func(a: s32, b: s32) -> s32;
            }
            world root {
                export ops;
            }
        "#;
        let interceptor_bytes = composable_interceptor::build(wit.to_string(), None, None).unwrap();

        let engine = engine();
        let component = Component::from_binary(&engine, &interceptor_bytes).unwrap();
        let mut linker = Linker::<HostState>::new(&engine);
        composable::interceptor::types::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();
        composable::interceptor::advice::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();

        let mut inst = linker.instance("test:math/ops@0.1.0").unwrap();
        inst.func_wrap(
            "add",
            |store: wasmtime::StoreContextMut<'_, HostState>, (x, y): (i32, i32)| {
                store
                    .data()
                    .target_calls
                    .lock()
                    .unwrap()
                    .push(format!("{x}+{y}"));
                Ok((x + y,))
            },
        )
        .unwrap();

        let state = HostState::new(mode);
        let calls = Arc::clone(&state.target_calls);
        let mut store = Store::new(&engine, state);
        let instance = linker.instantiate(&mut store, &component).unwrap();
        let iface = instance
            .get_export_index(&mut store, None, "test:math/ops@0.1.0")
            .unwrap();
        let func = instance
            .get_export_index(&mut store, Some(&iface), "add")
            .unwrap();
        let typed = instance
            .get_typed_func::<(i32, i32), (i32,)>(&mut store, &func)
            .unwrap();
        let res = typed.call(&mut store, (a, b)).map(|(v,)| v);
        let call_count = calls.lock().unwrap().len();
        (res, call_count)
    }

    #[test]
    fn proceed_modifies_args_and_accept_modifies_return() {
        // a=3 -> before multiplies by 10 -> 30; target computes 30+4=34; after adds 1 -> 35.
        let (res, calls) = build_and_run_add(AdviceMode::ModifyArgsAndReturn, 3, 4);
        assert_eq!(res.unwrap(), 35);
        assert_eq!(calls, 1);
    }

    #[test]
    fn skip_bypasses_target_and_returns_advice_value() {
        let (res, calls) = build_and_run_add(AdviceMode::SkipWith(999), 3, 4);
        assert_eq!(res.unwrap(), 999);
        assert_eq!(calls, 0);
    }

    #[test]
    fn before_error_traps_without_calling_target() {
        let (res, calls) = build_and_run_add(AdviceMode::BeforeError, 3, 4);
        assert!(res.is_err());
        assert_eq!(calls, 0);
    }

    #[test]
    fn after_error_traps_after_calling_target() {
        let (res, calls) = build_and_run_add(AdviceMode::AfterError, 3, 4);
        assert!(res.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn repeat_loops_with_modified_args_until_accepted() {
        // Starts at (7, 0) -> 7 (<10, repeat with a=8) -> 8 (<10, repeat with a=9)
        // -> 9 (<10, repeat with a=10) -> 10 (accept!). 4 total target calls.
        let (res, calls) = build_and_run_add(AdviceMode::RepeatUntil(10), 7, 0);
        assert_eq!(res.unwrap(), 10);
        assert_eq!(calls, 4);
    }

    #[test]
    fn proceed_and_accept_modify_strings() {
        let wit = r#"
            package test:greet@0.1.0;
            interface greeter {
                greet: func(name: string) -> string;
            }
            world root {
                export greeter;
            }
        "#;
        let interceptor_bytes = composable_interceptor::build(wit.to_string(), None, None).unwrap();

        let engine = engine();
        let component = Component::from_binary(&engine, &interceptor_bytes).unwrap();
        let mut linker = Linker::<HostState>::new(&engine);
        composable::interceptor::types::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();
        composable::interceptor::advice::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();
        linker
            .instance("test:greet/greeter@0.1.0")
            .unwrap()
            .func_wrap(
                "greet",
                |_store: wasmtime::StoreContextMut<'_, HostState>, (name,): (String,)| {
                    Ok((format!("Hello, {name}"),))
                },
            )
            .unwrap();

        let mut store = Store::new(&engine, HostState::new(AdviceMode::ModifyString));
        let instance = linker.instantiate(&mut store, &component).unwrap();
        let iface = instance
            .get_export_index(&mut store, None, "test:greet/greeter@0.1.0")
            .unwrap();
        let func = instance
            .get_export_index(&mut store, Some(&iface), "greet")
            .unwrap();
        let typed = instance
            .get_typed_func::<(String,), (String,)>(&mut store, &func)
            .unwrap();
        // "world" -> before uppercases to "WORLD" -> target returns "Hello, WORLD" -> after appends "!"
        let (out,) = typed.call(&mut store, ("world".to_string(),)).unwrap();
        assert_eq!(out, "Hello, WORLD!");
    }

    #[test]
    fn complex_params_and_return_pass_through_unchanged() {
        let wit = r#"
            package test:geo@0.1.0;
            interface geo {
                record point { x: s32, y: s32 }
                translate: func(p: point, dx: s32) -> point;
            }
            world root {
                export geo;
            }
        "#;
        let interceptor_bytes = composable_interceptor::build(wit.to_string(), None, None).unwrap();

        let engine = engine();
        let component = Component::from_binary(&engine, &interceptor_bytes).unwrap();
        let mut linker = Linker::<HostState>::new(&engine);
        composable::interceptor::types::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();
        composable::interceptor::advice::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();
        linker
            .instance("test:geo/geo@0.1.0")
            .unwrap()
            .func_new("translate", |_store, _ty, params, results| {
                let Val::Record(fields) = &params[0] else {
                    panic!("expected record");
                };
                let Val::S32(x) = fields[0].1 else {
                    panic!("x");
                };
                let Val::S32(y) = fields[1].1 else {
                    panic!("y");
                };
                let Val::S32(dx) = params[1] else {
                    panic!("dx");
                };
                results[0] = Val::Record(vec![
                    ("x".into(), Val::S32(x + dx)),
                    ("y".into(), Val::S32(y)),
                ]);
                Ok(())
            })
            .unwrap();

        let state = HostState::new(AdviceMode::PassComplex);
        let observed = Arc::clone(&state.observed_args);
        let mut store = Store::new(&engine, state);
        let instance = linker.instantiate(&mut store, &component).unwrap();
        let iface = instance
            .get_export_index(&mut store, None, "test:geo/geo@0.1.0")
            .unwrap();
        let func = instance
            .get_export_index(&mut store, Some(&iface), "translate")
            .unwrap();
        let f = instance.get_func(&mut store, func).unwrap();
        let mut results = [Val::Bool(false)];
        f.call(
            &mut store,
            &[
                Val::Record(vec![("x".into(), Val::S32(10)), ("y".into(), Val::S32(20))]),
                Val::S32(5),
            ],
            &mut results,
        )
        .unwrap();
        assert_eq!(
            results[0],
            Val::Record(vec![("x".into(), Val::S32(15)), ("y".into(), Val::S32(20))])
        );
        assert_eq!(
            observed.lock().unwrap()[0],
            vec![
                ("p".to_string(), "point".to_string()),
                ("dx".to_string(), "s32".to_string()),
            ]
        );
    }

    #[test]
    fn imported_resource_return_and_borrow_runtime_check() {
        let wit = r#"
            package test:handles@0.1.0;
            interface store {
                resource handle;
            }
            interface api {
                use store.{handle};
                make: func(v: s32) -> handle;
                read: func(h: borrow<handle>) -> s32;
            }
            world root {
                import store;
                export api;
            }
        "#;
        let interceptor_bytes = composable_interceptor::build(wit.to_string(), None, None).unwrap();

        let engine = engine();
        let component = Component::from_binary(&engine, &interceptor_bytes).unwrap();
        let mut linker = Linker::<HostState>::new(&engine);
        composable::interceptor::types::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();
        composable::interceptor::advice::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            |s| s,
        )
        .unwrap();

        #[derive(Debug)]
        struct MyHandle;

        linker
            .instance("test:handles/store@0.1.0")
            .unwrap()
            .resource(
                "handle",
                wasmtime::component::ResourceType::host::<MyHandle>(),
                |_store, _rep| Ok(()),
            )
            .unwrap();

        let mut api_inst = linker.instance("test:handles/api@0.1.0").unwrap();
        api_inst
            .func_wrap(
                "make",
                |_store: wasmtime::StoreContextMut<'_, HostState>, (v,): (i32,)| {
                    Ok((Resource::<MyHandle>::new_own(v as u32),))
                },
            )
            .unwrap();
        api_inst
            .func_wrap(
                "read",
                |_store: wasmtime::StoreContextMut<'_, HostState>, (h,): (Resource<MyHandle>,)| {
                    Ok((h.rep() as i32,))
                },
            )
            .unwrap();

        let mut store = Store::new(&engine, HostState::new(AdviceMode::ModifyArgsAndReturn));
        let instance = linker.instantiate(&mut store, &component).unwrap();
        let iface = instance
            .get_export_index(&mut store, None, "test:handles/api@0.1.0")
            .unwrap();
        let make = instance
            .get_export_index(&mut store, Some(&iface), "make")
            .unwrap();
        let read = instance
            .get_export_index(&mut store, Some(&iface), "read")
            .unwrap();

        let make_fn = instance
            .get_typed_func::<(i32,), (Resource<MyHandle>,)>(&mut store, &make)
            .unwrap();
        // before multiplies arg 7 by 10 -> 70; target returns Resource(70);
        // after sees complex(handle) and returns target's Resource(70) unchanged.
        let (handle,) = make_fn.call(&mut store, (7,)).unwrap();
        assert_eq!(handle.rep(), 70);

        // Passing a borrow<handle> through a factory-built component currently
        // traps on a composable-factory gap: received borrows aren't dropped
        // automatically before return. Once that gap is closed, update this
        // assertion to expect Ok(71) (70 + 1 from after()).
        let read_fn = instance
            .get_typed_func::<(Resource<MyHandle>,), (i32,)>(&mut store, &read)
            .unwrap();
        let read_err = read_fn
            .call(&mut store, (Resource::new_borrow(handle.rep()),))
            .unwrap_err();
        assert!(
            read_err.to_string().contains("borrow handles still remain"),
            "unexpected error: {read_err:#}"
        );
    }
}
