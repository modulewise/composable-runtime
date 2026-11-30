mod common;

use composable_runtime::{Runtime, Val};
use serde_json::json;

// 512 MiB in Wasm pages. Two of these exceed the instance's 1 GiB together.
const HALF_LIMIT_PAGES: u32 = 8192;

// Two core modules, each with its own one-page memory and a `grow` export.
fn component_with_two_memories() -> common::TestFile {
    let wat = r#"
        (component
            (core module $m
                (memory 1)
                (func (export "grow") (param i32) (result i32)
                    (memory.grow (local.get 0))
                )
            )
            (core instance $a (instantiate $m))
            (core instance $b (instantiate $m))
            (func $grow_a (param "pages" u32) (result s32) (canon lift (core func $a "grow")))
            (func $grow_b (param "pages" u32) (result s32) (canon lift (core func $b "grow")))
            (export "grow-a" (func $grow_a))
            (export "grow-b" (func $grow_b))
        )
    "#;
    common::create_wasm_test_file(wat)
}

async fn runtime(component_wasm: &common::TestFile) -> Runtime {
    let toml_content = format!(
        r#"
        [component.memories]
        uri = "{}"
        "#,
        component_wasm.display()
    );
    let toml_file = common::create_toml_test_file(&toml_content);
    Runtime::builder()
        .from_path(&*toml_file)
        .build()
        .await
        .expect("Failed to create runtime")
}

#[tokio::test]
async fn growth_past_the_instance_limit_across_memories_is_refused() {
    let component_wasm = component_with_two_memories();
    let runtime = runtime(&component_wasm).await;
    let component = runtime.get_component("memories").expect("component");
    let mut instance = runtime
        .instantiate("memories", None)
        .await
        .expect("Failed to instantiate");

    // memory.grow returns the old size in pages, or -1 when refused.
    let mut grow = async |name: &str| {
        instance
            .call(
                &component.functions[name],
                vec![Val::Json(json!(HALF_LIMIT_PAGES))],
            )
            .await
            .expect("Failed to call")
            .expect("expected a result")
            .into_json()
            .expect("expected JSON")
    };
    assert_eq!(grow("grow-a").await, json!(1));
    assert_eq!(grow("grow-b").await, json!(-1));
}

#[tokio::test]
async fn each_instance_has_its_own_limit() {
    let component_wasm = component_with_two_memories();
    let runtime = runtime(&component_wasm).await;

    for name in ["grow-a", "grow-b"] {
        let result = runtime
            .host()
            .invoke(
                "memories",
                name,
                vec![Val::Json(json!(HALF_LIMIT_PAGES))],
                None,
            )
            .await
            .expect("Failed to invoke")
            .expect("expected a result")
            .into_json()
            .expect("expected JSON");
        assert_eq!(result, json!(1));
    }
}
