//! The advice-backed interceptor as a [`ComponentBuilder`] on `composable-factory`.
//!
//! The generated interceptor mirrors the target's exports as both its own
//! exports and its own imports, and imports `composable:interceptor/advice@0.1.0`.
//! Each exported function either wraps the target call in the advice
//! before/after protocol or passes straight through when excluded by `patterns`.

use anyhow::{Context, Result, bail};
use composable_factory::wit::{PackageSource, WorldSource};
use composable_factory::world::{ExportedFunction, Imports};
use composable_factory::{ComponentBuilder, World};

use crate::matcher::Pattern;

/// The advice WIT (`types` and `advice` interfaces) imported by every
/// generated interceptor.
const ADVICE_WIT: &str = include_str!("../wit/advice.wit");

/// The world name `wit-parser` uses when decoding a component binary.
const DEFAULT_WORLD: &str = "root";

/// Where the target world comes from.
enum TargetSource {
    /// Raw WIT text and optional world name (defaults to `"root"`).
    WitText { wit: String, world: Option<String> },
    /// Binary-encoded WIT package (preserving `deps/`) and world name.
    WitPackage { bytes: Vec<u8>, world: String },
    /// Encoded wasm component binary.
    Component(Vec<u8>),
}

/// Factory that builds an advice-backed interceptor component over a target.
pub struct Interceptor {
    target: TargetSource,
    /// Function-selection patterns. Empty means intercept every exported function.
    patterns: Vec<Pattern>,
}

impl Interceptor {
    /// Build an interceptor from WIT text and comma-separated `patterns`.
    pub fn from_wit_text(
        wit: String,
        world: Option<String>,
        patterns: Option<&str>,
    ) -> Result<Self> {
        let patterns = parse_comma_patterns(patterns)?;
        Ok(Self {
            target: TargetSource::WitText { wit, world },
            patterns,
        })
    }

    /// Build an interceptor from an encoded WIT package, world name, and patterns.
    pub fn from_wit_package(
        bytes: Vec<u8>,
        world: impl Into<String>,
        patterns: &[&str],
    ) -> Result<Self> {
        let patterns = parse_slice_patterns(patterns)?;
        Ok(Self {
            target: TargetSource::WitPackage {
                bytes,
                world: world.into(),
            },
            patterns,
        })
    }

    /// Build an interceptor from component bytes and patterns.
    pub fn from_component(bytes: Vec<u8>, patterns: &[&str]) -> Result<Self> {
        let patterns = parse_slice_patterns(patterns)?;
        Ok(Self {
            target: TargetSource::Component(bytes),
            patterns,
        })
    }

    fn resolve_target(&self) -> Result<WorldSource> {
        match &self.target {
            TargetSource::WitText { wit, world } => {
                PackageSource::from_text(wit)?.world(world.as_deref().unwrap_or(DEFAULT_WORLD))
            }
            TargetSource::WitPackage { bytes, world } => {
                PackageSource::from_bytes(bytes)?.world(world)
            }
            TargetSource::Component(bytes) => WorldSource::from_component(bytes),
        }
    }

    /// Whether the function `func` on `iface` (`None` for a world-level
    /// function) is selected for interception. Empty patterns intercept all.
    fn is_intercepted(&self, iface: Option<&str>, func: &str) -> bool {
        self.patterns.is_empty() || self.patterns.iter().any(|p| p.matches(iface, func))
    }
}

impl ComponentBuilder for Interceptor {
    fn build_world(&self, world: &mut World) -> Result<()> {
        let target = self.resolve_target()?;
        if target.exports().is_empty() {
            bail!("No exports found in target world");
        }

        // Mirror the target's exports as both our own exports (drop-in surface)
        // and our own imports (so each generated body delegates to the target).
        world.add_exports(target.exports())?;
        world.add_imports(target.exports())?;

        // Import the advice interface (which transitively brings in `types`).
        let advice = PackageSource::from_text(ADVICE_WIT)?;
        world.add_imports(advice.interface("advice")?)
    }

    fn build_function(&self, function: &ExportedFunction, imports: &Imports) -> Result<()> {
        let pattern_iface = function
            .interface()
            .map(|i| i.qualified_name().unwrap_or_else(|| i.export_name()));
        if self.is_intercepted(pattern_iface.as_deref(), function.name()) {
            crate::advice::build_intercepted(function, imports)
        } else {
            crate::advice::build_passthrough(function, imports)
        }
    }
}

fn parse_comma_patterns(patterns: Option<&str>) -> Result<Vec<Pattern>> {
    patterns
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|p| Pattern::parse(p).with_context(|| format!("invalid pattern '{p}'")))
        .collect()
}

fn parse_slice_patterns(patterns: &[&str]) -> Result<Vec<Pattern>> {
    patterns
        .iter()
        .map(|p| Pattern::parse(p).with_context(|| format!("invalid pattern '{p}'")))
        .collect()
}
