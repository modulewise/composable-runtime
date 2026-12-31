mod common;

#[tokio::test]
async fn test_unsatisfied_import_for_component() {
    let handler_wasm = common::handler_wasm();

    let toml_content = format!(
        r#"
        [component.handler]
        uri = "{}"
        "#,
        handler_wasm.display()
    );

    let toml_file = common::create_toml_test_file(&toml_content);
    let err = composable_runtime::Runtime::builder()
        .from_path(toml_file.to_path_buf())
        .build()
        .await
        .err()
        .expect("unsatisfied import must fail");
    assert!(
        err.to_string()
            .contains("Component 'handler' has unsatisfied imports"),
        "{err:#}"
    );
}
