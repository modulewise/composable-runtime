//! Aspect-oriented programming for wasm components.
//!
//! Given a target component or WIT world, creates an interceptor component that
//! wraps exported functions with before and after advice hooks
//! (`composable:interceptor/advice@0.1.0`). The generated interceptor, target,
//! and advice components can then be composed using standard wasm component
//! model tooling.
//!
//! # Entry points
//!
//! - [`build`]: build from WIT text (used by the `interceptor-factory` component)
//! - [`create_from_wit`]: create from a WIT file or directory and world name
//! - [`create_from_component`]: create from an existing component `.wasm` binary

mod advice;
pub mod factory;
mod matcher;

use std::path::Path;

use anyhow::Result;

pub use factory::Interceptor;

/// Build an interceptor component from WIT text.
///
/// - `wit`: WIT source text (for example from `${wit(<target>)}`)
/// - `world`: world name in `wit` (defaults to `"root"`, the name `wit-parser`
///   uses for a decoded component's world)
/// - `patterns`: comma-separated match patterns for selective interception
///   (`None` or empty intercepts every exported function)
pub fn build(wit: String, world: Option<String>, patterns: Option<&str>) -> Result<Vec<u8>> {
    composable_factory::build(&Interceptor::from_wit_text(wit, world, patterns)?)
}

/// Create an interceptor component for a WIT world at a file path.
///
/// - `wit_path`: path to a WIT file or directory (resolving `deps/` if present)
/// - `world`: world name whose exports define the interceptor contract
/// - `patterns`: match patterns for selective interception (empty = intercept all)
pub fn create_from_wit(wit_path: &Path, world: &str, patterns: &[&str]) -> Result<Vec<u8>> {
    let mut resolve = wit_parser::Resolve::default();
    let (package, _) = resolve.push_path(wit_path)?;
    let encoded = wit_component::encode(&resolve, package, false)?;
    composable_factory::build(&Interceptor::from_wit_package(encoded, world, patterns)?)
}

/// Create an interceptor component from an existing component binary.
///
/// Extracts the world from the component's embedded WIT, then creates an
/// interceptor mirroring its exports.
///
/// - `component`: a valid wasm component binary
/// - `patterns`: match patterns for selective interception (empty = intercept all)
pub fn create_from_component(component: &[u8], patterns: &[&str]) -> Result<Vec<u8>> {
    composable_factory::build(&Interceptor::from_component(component.to_vec(), patterns)?)
}
