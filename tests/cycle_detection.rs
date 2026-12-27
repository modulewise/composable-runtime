mod common;
use composable_runtime::Runtime;

#[tokio::test]
#[should_panic(expected = "Circular dependency detected")]
async fn test_circular_dependency() {
    let simple_component = "(component)";
    let a_wasm = common::create_wasm_test_file(simple_component);
    let b_wasm = common::create_wasm_test_file(simple_component);

    let toml_content = format!(
        r#"
        [component.component-a]
        uri = "{}"
        imports = ["component-b"]

        [component.component-b]
        uri = "{}"
        imports = ["component-a"]
        "#,
        a_wasm.display(),
        b_wasm.display()
    );

    let toml_file = common::create_toml_test_file(&toml_content);
    Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build_graph()
        .await
        .unwrap();
}
