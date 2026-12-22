wit_bindgen::generate!({
    path: "wit",
    world: "interceptor-factory",
    generate_all,
});

struct Factory;

impl exports::composable::factory::factory::Guest for Factory {
    async fn build() -> Result<Vec<u8>, String> {
        let wit = config("wit")?.ok_or_else(|| "no `config.wit` set".to_string())?;
        let world = config("world")?;
        let patterns = config("patterns")?;

        composable_interceptor::build(wit, world, patterns.as_deref()).map_err(|e| format!("{e:#}"))
    }
}

fn config(key: &str) -> Result<Option<String>, String> {
    wasi::config::store::get(key).map_err(|e| format!("reading config '{key}': {e:?}"))
}

export!(Factory);
