//! A factory that creates a function-adapter component.

use anyhow::{Context, Result};

use composable_factory::wit::PackageSource;
use composable_factory::world::{
    ExportedFunction, ImportedFunction, Imports, Kind, Param, Type, Value, ValueSpec, arm,
};
use composable_factory::{ComponentBuilder, World};

use crate::deserializer::JsonDeserializer;
use crate::serializer::JsonSerializer;

const MAPPER_WIT: &str = include_str!("../wit/mapper.wit");
const FUNCTION_WIT: &str = include_str!("../wit/function.wit");

/// The name wit-parser uses for the world of a decoded component.
const DEFAULT_WORLD: &str = "root";

/// The function-adapter factory.
pub struct Factory {
    /// The WIT of the component to adapt.
    wit: String,
    /// The world in `wit` that contains the exported function to be exposed.
    world: Option<String>,
    /// The function on the target to expose. If only one, that is the default.
    function: Option<String>,
    /// Optional function description, surfaced in `metadata`.
    description: Option<String>,
}

impl Factory {
    pub fn new(
        wit: String,
        world: Option<String>,
        function: Option<String>,
        description: Option<String>,
    ) -> Self {
        Factory {
            wit,
            world,
            function,
            description,
        }
    }
}

impl ComponentBuilder for Factory {
    fn build_world(&self, world: &mut World) -> Result<()> {
        let target = PackageSource::from_text(&self.wit)?
            .world(self.world.as_deref().unwrap_or(DEFAULT_WORLD))?;
        world.add_imports(target.exports())?;

        let mapper = PackageSource::from_text(MAPPER_WIT)?;
        world.add_imports(mapper.interface("serializer")?)?;
        world.add_imports(mapper.interface("deserializer")?)?;

        let function = PackageSource::from_text(FUNCTION_WIT)?;
        world.add_exports(function.interface("function")?)
    }

    fn build_function(&self, function: &ExportedFunction, imports: &Imports) -> Result<()> {
        let name = function.name().to_string();
        match name.as_str() {
            "metadata" => self.build_metadata(function, imports),
            "call" => self.build_call(function, imports),
            other => anyhow::bail!("unexpected function '{other}'"),
        }
    }
}

impl Factory {
    /// The target function.
    fn target(&self, imports: &Imports) -> Result<(String, ImportedFunction)> {
        let candidates = self.candidates(imports)?;
        if candidates.is_empty() {
            anyhow::bail!("target exports no functions to adapt");
        }
        let selected = match self.function.as_deref() {
            // A selector is always matched, not overridden by a lone function.
            Some(selected) => selected,
            // Absent selector is okay if there is exactly one function.
            None if candidates.len() == 1 => {
                return Ok(candidates.into_iter().next().expect("exactly one function"));
            }
            None => anyhow::bail!(
                "target exports {} functions; a `function` selector must choose one ({})",
                candidates.len(),
                candidates
                    .iter()
                    .map(|(q, _)| q.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        candidates
            .into_iter()
            .find(|(qualified, f)| qualified == selected || f.name() == selected)
            .with_context(|| format!("no target function matches \"{selected}\""))
    }

    fn candidates(&self, imports: &Imports) -> Result<Vec<(String, ImportedFunction)>> {
        let mut candidates = Vec::new();
        for interface in imports.interfaces() {
            if matches!(interface.name(), Some("serializer" | "deserializer")) {
                continue;
            }
            // Keyed by the interface's leaf name, or its explicit name for a
            // named or inline interface.
            let import_name = interface.import_name();
            let prefix = match (interface.name(), interface.qualified_name()) {
                (Some(name), Some(qualified)) if qualified == import_name => name.to_string(),
                _ => import_name,
            };
            for func in interface.functions()? {
                candidates.push((format!("{prefix}.{}", func.name()), func));
            }
        }
        // World-level exports of the target.
        for func in imports.functions()? {
            candidates.push((func.name().to_string(), func));
        }
        Ok(candidates)
    }

    /// Derive schemas from the target function. A target returning a `result`
    /// has its `ok` described by the output schema and its `err` by the error
    /// schema. Any other target has no error schema.
    fn build_metadata(&self, function: &ExportedFunction, imports: &Imports) -> Result<()> {
        let (function_name, target) = self.target(imports)?;
        let input_schema = composable_factory::schema::input_schema(&target.params()).to_string();
        let (output_schema, error_schema) = match result_cases(target.result_type()) {
            Some((ok, err)) => (
                composable_factory::schema::output_schema(ok),
                Some(composable_factory::schema::output_schema(err).to_string()),
            ),
            None => (
                composable_factory::schema::output_schema(target.result_type()),
                None,
            ),
        };

        let spec = ValueSpec::ok(ValueSpec::record([
            ("name", ValueSpec::string(&function_name)),
            (
                "description",
                ValueSpec::optional_string(self.description.as_deref()),
            ),
            ("input-schema", ValueSpec::string(input_schema)),
            (
                "output-schema",
                ValueSpec::string(output_schema.to_string()),
            ),
            (
                "error-schema",
                ValueSpec::optional_string(error_schema.as_deref()),
            ),
        ]));

        function
            .result()
            .context("the metadata export must have a result type")?
            .value()
            .write(&spec)
    }

    /// Deserialize the JSON input into the target function's params via the
    /// deserializer visitor, serialize its result to JSON via the serializer
    /// visitor, and write the JSON value as the function result. A target's
    /// `result` is written case for case, its `ok` as the function's `ok` and
    /// its `err` as the function's `err`. Any other return value is `ok`.
    fn build_call(&self, function: &ExportedFunction, imports: &Imports) -> Result<()> {
        let (_, target) = self.target(imports)?;

        let input = function.param("input")?.receive()?;

        // Deserialize one arg per target param from the JSON.
        let params = target.params();
        let names: Vec<&str> = params.iter().map(|p| p.name()).collect();
        let mut deserializer =
            JsonDeserializer::new(imports.interface("deserializer")?, input, &names)?;

        let mut args = Vec::new();
        for param in &params {
            let arg = param.value()?;
            arg.write_with(&mut deserializer)?;
            args.push(arg);
        }

        // Call the target with the deserialized args.
        let result = target.call(&args)?;

        // Release the deserializer.
        deserializer.close()?;

        let output = function
            .result()
            .context("the function export must have a result type")?
            .value();

        // A target's `ok` is what the function returns on success, and its
        // `err` is what the function reports as a failure.
        if let Some(result) = &result
            && matches!(result.ty().kind(), Kind::Result { .. })
        {
            return result.dispatch(vec![
                arm("ok", |payload| {
                    write_case(&output, "ok", payload.as_ref(), imports)
                }),
                arm("err", |payload| {
                    write_case(&output, "err", payload.as_ref(), imports)
                }),
            ]);
        }

        // Any other return value, or none, is the function's `ok`.
        write_case(&output, "ok", result.as_ref(), imports)
    }
}

/// The `ok` and `err` types of a `result`, or none for any other type.
fn result_cases(ty: Option<Type>) -> Option<(Option<Type>, Option<Type>)> {
    match ty?.kind() {
        Kind::Result { ok, err } => Some((ok, err)),
        _ => None,
    }
}

/// Write `value` as JSON into the `case` (`ok` or `err`) of the function's
/// `output`, or JSON `null` when there is no value.
fn write_case(output: &Value, case: &str, value: Option<&Value>, imports: &Imports) -> Result<()> {
    let mut serializer = JsonSerializer::new(imports.interface("serializer")?)?;
    match value {
        Some(value) => value.read_with(&mut serializer)?,
        None => serializer.add_null()?,
    }
    let json = serializer.into_json()?;
    let spec = match case {
        "ok" => ValueSpec::ok(json),
        "err" => ValueSpec::err(json),
        other => anyhow::bail!("a function's result has no case '{other}'"),
    };
    output.write(&spec)
}
