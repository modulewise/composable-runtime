//! Component materialization worklist: reads and parses component bytes once,
//! invokes `factory:` components once their inputs are typed, matches and
//! expands `[interceptor.*]` definitions (including advice wrappers via
//! `interceptor-factory`), and builds the finalized `ComponentGraph` for
//! composition.

use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::graph::{ComponentGraph, Edge, Node};
use super::interceptor::{
    CompiledInterceptor, InterceptedCapability, InterceptorStep, expand_capability_chains,
    expand_component_chain, is_advice_exports, is_synthetic_name, match_candidate,
    rewrite_capability_imports,
};
use super::registry::{
    BootstrapRegistry, Capability, CapabilityRegistry, PreloadedComponents,
    compose_parsed_component,
};
use super::resolver::Resolvers;
use super::wit::{ParsedComponent, Parser};
use crate::config::processor::wit_references;
use crate::types::{CapabilityDefinition, ComponentDefinition, ComponentMetadata};

/// Maximum depth of chained `factory:` invocations during materialization.
const MAX_FACTORY_DEPTH: usize = 16;

/// A capability matched by one or more `[interceptor.*]` definitions, already
/// renamed to `_<name>$0` in both `CapabilityDefinition` and `CapabilityRegistry`.
pub(crate) struct MatchedCapability {
    pub(crate) original_name: String,
    pub(crate) base_name: String,
    pub(crate) scope: String,
    pub(crate) interfaces: Vec<String>,
    pub(crate) interceptor_indices: Vec<usize>,
}

/// Output of materialization, handed directly into component composition.
pub(crate) struct MaterializedGraph {
    pub(crate) graph: ComponentGraph,
    pub(crate) preloaded: PreloadedComponents,
}

/// Match all capabilities against compiled `[interceptor.*]` selectors before
/// `CapabilityRegistry` is sealed into `Arc`. Matched capabilities are renamed
/// in place from `<name>` to `_<name>$0` in both `capabilities` and
/// `capabilities_map`.
pub(crate) fn match_and_rename_capabilities(
    capabilities: &mut [CapabilityDefinition],
    capabilities_map: &mut HashMap<String, Capability>,
    interceptors: &mut [CompiledInterceptor],
) -> Result<Vec<MatchedCapability>> {
    let mut matched_caps = Vec::new();

    for cap in capabilities.iter_mut() {
        let interfaces = capabilities_map
            .get(&cap.name)
            .map(|c| c.interfaces.clone())
            .unwrap_or_default();
        let selectable = cap.to_selectable(&interfaces);
        let matched = match_candidate(&cap.name, &selectable, interceptors)?;
        if matched.is_empty() {
            continue;
        }

        let original_name = cap.name.clone();
        let base_name = format!("_{original_name}$0");
        cap.name = base_name.clone();

        if let Some(entry) = capabilities_map.remove(&original_name) {
            capabilities_map.insert(base_name.clone(), entry);
        }

        matched_caps.push(MatchedCapability {
            original_name,
            base_name,
            scope: cap.scope.clone(),
            interfaces,
            interceptor_indices: matched,
        });
    }

    Ok(matched_caps)
}

/// Drives component materialization: early concurrent byte reads, single-parse
/// typing, `factory:` execution, `[interceptor.*]` matching/expansion, and
/// finalized `ComponentGraph` construction.
pub(crate) struct Materializer<'a> {
    resolvers: &'a Arc<Resolvers>,
    bootstrap_registry: &'a BootstrapRegistry,
    capability_registry: &'a CapabilityRegistry,
    interceptor_factory_uri: &'a str,

    comp_order: Vec<String>,
    comp_map: HashMap<String, ComponentDefinition>,
    cap_map: HashMap<String, CapabilityDefinition>,
    interceptors: Vec<CompiledInterceptor>,
    template_only_names: HashSet<String>,

    by_uri: HashMap<String, Arc<ParsedComponent>>,
    by_name: HashMap<String, Arc<ParsedComponent>>,
    wit_by_name: HashMap<String, String>,
    interceptor_edges: Vec<(String, String, i32)>,
    matched_targets: HashSet<String>,
    intercepted_caps: HashMap<String, InterceptedCapability>,
    prebuilt: HashSet<String>,
    factory_depth: HashMap<String, usize>,
}

impl<'a> Materializer<'a> {
    pub(crate) fn new(
        resolvers: &'a Arc<Resolvers>,
        bootstrap_registry: &'a BootstrapRegistry,
        capability_registry: &'a CapabilityRegistry,
        interceptor_factory_uri: &'a str,
    ) -> Self {
        Self {
            resolvers,
            bootstrap_registry,
            capability_registry,
            interceptor_factory_uri,
            comp_order: Vec::new(),
            comp_map: HashMap::new(),
            cap_map: HashMap::new(),
            interceptors: Vec::new(),
            template_only_names: HashSet::new(),
            by_uri: HashMap::new(),
            by_name: HashMap::new(),
            wit_by_name: HashMap::new(),
            interceptor_edges: Vec::new(),
            matched_targets: HashSet::new(),
            intercepted_caps: HashMap::new(),
            prebuilt: HashSet::new(),
            factory_depth: HashMap::new(),
        }
    }

    /// Materialize component definitions and interceptors:
    /// 1. Concurrently read and parse all distinct file/OCI component URIs once.
    /// 2. Drain a worklist expanding matched capability interceptors, matching
    ///    newly typed components against `[interceptor.*]` (expanding ready &
    ///    advice chains), and running ready `factory:` definitions.
    /// 3. Rewrite imports targeting intercepted capabilities and construct the
    ///    final `ComponentGraph`.
    pub(crate) async fn materialize(
        mut self,
        components: Vec<ComponentDefinition>,
        capabilities: Vec<CapabilityDefinition>,
        interceptors: Vec<CompiledInterceptor>,
        mut pending_matched_caps: Vec<MatchedCapability>,
    ) -> Result<MaterializedGraph> {
        self.init(components, &capabilities, interceptors)?;

        // 1. Concurrently read & parse all non-factory component URIs.
        //    `[interceptor.*]` URIs are NOT fetched yet; they are read lazily
        //    only when their `target` matches a component or capability.
        let initial_uris: Vec<String> = self
            .comp_map
            .values()
            .map(|c| c.uri.clone())
            .filter(|uri| !uri.starts_with("factory:"))
            .collect();
        self.fetch_and_parse_uris(initial_uris).await?;

        for i in 0..self.comp_order.len() {
            let name = self.comp_order[i].clone();
            let uri = &self.comp_map[&name].uri;
            if let Some(parsed) = self.by_uri.get(uri) {
                self.record_parsed(&name, Arc::clone(parsed));
            }
        }

        // 2. Worklist loop: expand matched capabilities, match newly typed
        //    candidates, and run ready `factory:` definitions until fixed point.
        loop {
            let mut made_progress = false;

            if !pending_matched_caps.is_empty() {
                let (still_pending, cap_progress) = self
                    .expand_pending_capabilities(pending_matched_caps)
                    .await?;
                pending_matched_caps = still_pending;
                made_progress |= cap_progress;
            }

            made_progress |= self.match_candidates().await?;
            made_progress |= self.materialize_ready_factories().await?;

            if !made_progress {
                break;
            }
        }

        // 3. Warn for any `[interceptor.*]` whose `target` matched nothing.
        for ic in &self.interceptors {
            if !ic.matched {
                tracing::warn!(
                    "Interceptor '{}' target '{}' matched no components or capabilities",
                    ic.def.name,
                    ic.def.target
                );
            }
        }

        // 4. Rewrite intercepted-capability imports across all remaining
        //    components (skipping components already built during
        //    materialization, which were rewritten before being built).
        if !self.intercepted_caps.is_empty() {
            for name in &self.comp_order {
                if self.prebuilt.contains(name) {
                    continue;
                }
                if let Some(parsed) = self.by_name.get(name)
                    && let Some(def) = self.comp_map.get_mut(name)
                {
                    rewrite_capability_imports(def, &parsed.imports, &self.intercepted_caps);
                }
            }
        }

        // 5. Drop template-only interceptor components and build the final graph.
        let final_components: Vec<ComponentDefinition> = self
            .comp_order
            .into_iter()
            .filter(|name| !self.template_only_names.contains(name))
            .filter_map(|name| self.comp_map.remove(&name))
            .collect();

        let graph =
            ComponentGraph::build(&final_components, &capabilities, &self.interceptor_edges)?;

        Ok(MaterializedGraph {
            graph,
            preloaded: PreloadedComponents {
                parsed_by_name: self.by_name,
                wit_by_name: self.wit_by_name,
                prebuilt: self.prebuilt,
            },
        })
    }

    fn init(
        &mut self,
        components: Vec<ComponentDefinition>,
        capabilities: &[CapabilityDefinition],
        interceptors: Vec<CompiledInterceptor>,
    ) -> Result<()> {
        // Validate `[component].interceptors` references upfront.
        let initial_comp_names: HashSet<&str> =
            components.iter().map(|c| c.name.as_str()).collect();
        for comp in &components {
            for ic_name in &comp.interceptors {
                if !initial_comp_names.contains(ic_name.as_str()) {
                    bail!(
                        "Component '{}' references interceptor '{}', which is not defined.",
                        comp.name,
                        ic_name
                    );
                }
            }
        }

        // Identify template-only components (referenced only in `interceptors`,
        // never imported, invoked as a factory, or referenced by `${wit(...)}`).
        let prop_interceptor_names: HashSet<String> = components
            .iter()
            .flat_map(|c| c.interceptors.iter().cloned())
            .collect();
        let mut referenced_names: HashSet<String> = HashSet::new();
        for comp in &components {
            referenced_names.extend(comp.imports.iter().cloned());
            if let Some(factory_name) = comp.uri.strip_prefix("factory:") {
                referenced_names.insert(factory_name.to_string());
            }
            for wit_ref in wit_references(&comp.config) {
                referenced_names.insert(wit_ref.to_string());
            }
        }
        for ic in &interceptors {
            referenced_names.extend(ic.def.imports.iter().cloned());
            if let Some(factory_name) = ic.def.uri.strip_prefix("factory:") {
                referenced_names.insert(factory_name.to_string());
            }
            for wit_ref in wit_references(&ic.def.config) {
                referenced_names.insert(wit_ref.to_string());
            }
        }
        self.template_only_names = prop_interceptor_names
            .difference(&referenced_names)
            .cloned()
            .collect();

        self.comp_order = components.iter().map(|c| c.name.clone()).collect();
        self.comp_map = components
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect();
        self.cap_map = capabilities
            .iter()
            .map(|c| (c.name.clone(), c.clone()))
            .collect();
        self.interceptors = interceptors;
        Ok(())
    }

    fn record_parsed(&mut self, name: &str, parsed: Arc<ParsedComponent>) {
        if let Some(wit) = &parsed.wit {
            self.wit_by_name.insert(name.to_string(), wit.clone());
        }
        self.by_name.insert(name.to_string(), parsed);
    }

    fn add_components(&mut self, components: Vec<ComponentDefinition>) {
        for comp in components {
            let name = comp.name.clone();
            if let Some(parsed) = self.by_uri.get(&comp.uri) {
                self.record_parsed(&name, Arc::clone(parsed));
            }
            self.comp_order.push(name.clone());
            self.comp_map.insert(name, comp);
        }
    }

    /// Ensure all URIs referenced by `interceptor_indices` are resolved into
    /// `by_uri` (batching non-factory fetches concurrently and invoking any
    /// ready `factory:` URIs). Returns `(all_ready, any_factory_materialized)`.
    async fn ensure_interceptor_uris_ready(&mut self, indices: &[usize]) -> Result<(bool, bool)> {
        let needed_uris: Vec<String> = indices
            .iter()
            .map(|&idx| self.interceptors[idx].def.uri.clone())
            .filter(|uri| !uri.starts_with("factory:") && !self.by_uri.contains_key(uri))
            .collect();
        self.fetch_and_parse_uris(needed_uris).await?;

        let mut all_ready = true;
        let mut any_materialized = false;
        for &idx in indices {
            let uri = self.interceptors[idx].def.uri.clone();
            if !self.by_uri.contains_key(&uri)
                && let Some(factory_name) = uri.strip_prefix("factory:")
            {
                if let Some((parsed, _)) = self.invoke_factory(&uri, factory_name, &uri).await? {
                    self.by_uri.insert(uri, parsed);
                    any_materialized = true;
                } else {
                    all_ready = false;
                }
            }
        }
        Ok((all_ready, any_materialized))
    }

    async fn expand_pending_capabilities(
        &mut self,
        pending: Vec<MatchedCapability>,
    ) -> Result<(Vec<MatchedCapability>, bool)> {
        // Batch-fetch all non-factory interceptor URIs across pending capabilities once.
        let batch_uris: Vec<String> = pending
            .iter()
            .flat_map(|mc| mc.interceptor_indices.iter())
            .map(|&idx| self.interceptors[idx].def.uri.clone())
            .filter(|uri| !uri.starts_with("factory:") && !self.by_uri.contains_key(uri))
            .collect();
        self.fetch_and_parse_uris(batch_uris).await?;

        let mut still_pending = Vec::new();
        let mut made_progress = false;

        for mc in pending {
            let (all_ready, any_materialized) = self
                .ensure_interceptor_uris_ready(&mc.interceptor_indices)
                .await?;
            made_progress |= any_materialized;
            if all_ready {
                self.apply_matched_capability(&mc)?;
                made_progress = true;
            } else {
                still_pending.push(mc);
            }
        }

        Ok((still_pending, made_progress))
    }

    async fn match_candidates(&mut self) -> Result<bool> {
        let mut made_progress = false;
        let candidates: Vec<String> = self
            .comp_order
            .iter()
            .filter(|name| {
                !is_synthetic_name(name)
                    && !self.template_only_names.contains(*name)
                    && !self.matched_targets.contains(*name)
                    && self.by_name.contains_key(*name)
            })
            .cloned()
            .collect();

        for name in candidates {
            // If this component has explicit `[component].interceptors`, wait
            // until all referenced template components are typed.
            let prop_ics = self.comp_map[&name].interceptors.clone();
            if prop_ics
                .iter()
                .any(|ic_name| !self.by_name.contains_key(ic_name))
            {
                continue;
            }

            let parsed = Arc::clone(&self.by_name[&name]);
            let metadata = ComponentMetadata {
                name: name.clone(),
                namespace: parsed.metadata.namespace.clone(),
                package: parsed.metadata.name.clone(),
                labels: self.comp_map[&name].labels.clone(),
                dependents: None,
                exports: parsed.exports.clone(),
            };
            let selectable = metadata.to_selectable();

            let matched_indices = match_candidate(&name, &selectable, &mut self.interceptors)?;

            if prop_ics.is_empty() && matched_indices.is_empty() {
                self.matched_targets.insert(name);
                continue;
            }

            let (all_ic_uris_ready, any_materialized) =
                self.ensure_interceptor_uris_ready(&matched_indices).await?;
            made_progress |= any_materialized;
            if !all_ic_uris_ready {
                continue;
            }

            self.matched_targets.insert(name.clone());

            // Build combined chain: `[component].interceptors` (reversed so
            // innermost first), then matched `[interceptor.*]` layered outside.
            let mut steps = Vec::with_capacity(prop_ics.len() + matched_indices.len());
            for ic_name in prop_ics.iter().rev() {
                let ic_def = &self.comp_map[ic_name];
                let ic_parsed = &self.by_name[ic_name];
                steps.push(InterceptorStep {
                    source_name: ic_name.clone(),
                    uri: ic_def.uri.clone(),
                    imports: ic_def.imports.clone(),
                    config: ic_def.config.clone(),
                    patterns: Vec::new(),
                    is_advice: is_advice_exports(&ic_parsed.exports),
                });
            }
            for &idx in &matched_indices {
                let ic_def = &self.interceptors[idx].def;
                let ic_parsed = &self.by_uri[&ic_def.uri];
                steps.push(InterceptorStep {
                    source_name: ic_def.name.clone(),
                    uri: ic_def.uri.clone(),
                    imports: ic_def.imports.clone(),
                    config: ic_def.config.clone(),
                    patterns: ic_def.patterns.clone(),
                    is_advice: is_advice_exports(&ic_parsed.exports),
                });
            }

            let mut original_def = self.comp_map.remove(&name).unwrap();
            let expansion =
                expand_component_chain(&mut original_def, &steps, self.interceptor_factory_uri)?;
            let base_name = expansion.base_name;

            // Move original's parsed entry to `_<name>$0`; keep WIT under both
            // `<name>` and `_<name>$0` so `${wit(<name>)}` needs no waiting.
            if let Some(orig_parsed) = self.by_name.remove(&name) {
                if let Some(wit) = &orig_parsed.wit {
                    self.wit_by_name.insert(name.clone(), wit.clone());
                }
                self.record_parsed(&base_name, orig_parsed);
            }
            if let Some(depth) = self.factory_depth.get(&name).copied() {
                self.factory_depth.insert(base_name.clone(), depth);
            }

            self.comp_map.insert(base_name.clone(), original_def);
            if let Some(pos) = self.comp_order.iter().position(|n| n == &name) {
                self.comp_order[pos] = base_name;
            }

            if expansion.used_advice && !self.by_uri.contains_key(self.interceptor_factory_uri) {
                self.fetch_and_parse_uris(vec![self.interceptor_factory_uri.to_string()])
                    .await?;
            }

            self.add_components(expansion.components);
            self.interceptor_edges.extend(expansion.edges);
            made_progress = true;
        }

        Ok(made_progress)
    }

    async fn materialize_ready_factories(&mut self) -> Result<bool> {
        let mut made_progress = false;
        let unmaterialized_factories: Vec<String> = self
            .comp_order
            .iter()
            .filter(|name| {
                !self.by_name.contains_key(*name)
                    && self
                        .comp_map
                        .get(*name)
                        .is_some_and(|c| c.uri.starts_with("factory:"))
            })
            .cloned()
            .collect();

        for comp_name in unmaterialized_factories {
            let uri = self.comp_map[&comp_name].uri.clone();
            let Some(factory_name) = uri.strip_prefix("factory:") else {
                continue;
            };

            let label = format!("Component '{comp_name}'");
            if let Some((parsed, depth)) = self.invoke_factory(&uri, factory_name, &label).await? {
                self.record_parsed(&comp_name, parsed);
                self.factory_depth.insert(comp_name, depth);
                made_progress = true;
            }
        }

        Ok(made_progress)
    }

    fn apply_matched_capability(&mut self, mc: &MatchedCapability) -> Result<()> {
        let mut steps_with_exports = Vec::with_capacity(mc.interceptor_indices.len());
        for &idx in &mc.interceptor_indices {
            let ic_def = &self.interceptors[idx].def;
            let parsed = &self.by_uri[&ic_def.uri];
            let step = InterceptorStep {
                source_name: ic_def.name.clone(),
                uri: ic_def.uri.clone(),
                imports: ic_def.imports.clone(),
                config: ic_def.config.clone(),
                patterns: ic_def.patterns.clone(),
                is_advice: is_advice_exports(&parsed.exports),
            };
            steps_with_exports.push((step, parsed.exports.clone()));
        }

        let expanded = expand_capability_chains(
            &mc.original_name,
            &mc.base_name,
            &mc.scope,
            &mc.interfaces,
            &steps_with_exports,
        )?;

        self.add_components(expanded.components);
        self.interceptor_edges.extend(expanded.edges);
        self.matched_targets.insert(mc.original_name.clone());
        self.intercepted_caps
            .insert(mc.original_name.clone(), expanded.info);
        Ok(())
    }

    /// Concurrently resolve and parse any distinct non-factory URIs not yet in `by_uri`.
    async fn fetch_and_parse_uris(&mut self, uris: Vec<String>) -> Result<()> {
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for uri in uris {
            if !uri.starts_with("factory:")
                && !self.by_uri.contains_key(&uri)
                && seen.insert(uri.clone())
            {
                missing.push(uri);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        let mut join_set = tokio::task::JoinSet::new();
        for uri in missing {
            let resolvers = Arc::clone(self.resolvers);
            join_set.spawn(async move {
                let bytes = resolvers
                    .resolve(&uri)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to resolve '{uri}': {e}"))?;
                let parsed = Parser::parse_component(Arc::from(bytes))
                    .map_err(|e| anyhow::anyhow!("Failed to parse component '{uri}': {e}"))?;
                Ok::<_, anyhow::Error>((uri, Arc::new(parsed)))
            });
        }

        while let Some(joined) = join_set.join_next().await {
            let (uri, parsed) = joined??;
            self.by_uri.insert(uri, parsed);
        }
        Ok(())
    }

    /// If `factory_name`'s closure and `${wit(...)}` inputs are ready, build
    /// the closure, invoke `uri`, and parse the resulting component. Returns
    /// `Ok(None)` if not yet ready, or `Ok(Some((parsed, depth)))` once built.
    async fn invoke_factory(
        &mut self,
        uri: &str,
        factory_name: &str,
        label: &str,
    ) -> Result<Option<(Arc<ParsedComponent>, usize)>> {
        if self.cap_map.contains_key(factory_name)
            || self.intercepted_caps.contains_key(factory_name)
        {
            bail!("{label}: factory '{factory_name}' is a capability, not a component");
        }
        let Some(depth) = self.ready_factory_depth(factory_name) else {
            return Ok(None);
        };
        if depth > MAX_FACTORY_DEPTH {
            bail!("Factory chain for {label} exceeds maximum depth of {MAX_FACTORY_DEPTH}");
        }
        self.build_factory_closure(factory_name)?;
        let bytes = self
            .resolvers
            .resolve(uri)
            .await
            .map_err(|e| anyhow::anyhow!("{label}: {e}"))?;
        let parsed = Parser::parse_component(Arc::from(bytes))
            .map_err(|e| anyhow::anyhow!("{label}: failed to parse: {e}"))?;
        Ok(Some((Arc::new(parsed), depth)))
    }

    /// Check whether `factory_name` and its entire runtime dependency closure
    /// are typed, already matched for interception (so a factory is intercepted
    /// before being invoked), and have all `${wit(...)}` targets typed.
    ///
    /// Returns `Some(depth)` when ready, or `None` when still waiting.
    fn ready_factory_depth(&self, factory_name: &str) -> Option<usize> {
        let mut max_dep = 0usize;
        let mut visited = HashSet::new();
        let mut stack = vec![factory_name.to_string()];

        while let Some(name) = stack.pop() {
            if !visited.insert(name.clone()) {
                continue;
            }
            if let Some(&d) = self.factory_depth.get(&name) {
                max_dep = max_dep.max(d);
            }
            if self.cap_map.contains_key(&name) {
                continue;
            }
            // For a multi-group intercepted capability (where no single node
            // took the bare capability name), follow its base capability and
            // all chain heads. A single-group head lives in `comp_map` under
            // the capability's name and is checked directly below.
            if !self.comp_map.contains_key(&name)
                && let Some(ic_cap) = self.intercepted_caps.get(&name)
            {
                stack.push(ic_cap.base_name.clone());
                for chain in &ic_cap.chains {
                    stack.push(chain.head_name.clone());
                }
                continue;
            }
            let comp = self.comp_map.get(&name)?;
            if !self.by_name.contains_key(&name) || !comp.interceptors.is_empty() {
                return None;
            }
            if !is_synthetic_name(&name)
                && !self.template_only_names.contains(&name)
                && !self.matched_targets.contains(&name)
            {
                return None;
            }
            for wit_ref in wit_references(&comp.config) {
                if !self.wit_by_name.contains_key(wit_ref) {
                    return None;
                }
                if let Some(&d) = self.factory_depth.get(wit_ref) {
                    max_dep = max_dep.max(d);
                }
            }
            for imp in &comp.imports {
                stack.push(imp.clone());
            }
            for (inner, outer, _) in &self.interceptor_edges {
                if outer == &name {
                    stack.push(inner.clone());
                }
            }
        }

        Some(max_dep + 1)
    }

    /// Compose and register `factory_name` and all unbuilt components in its
    /// transitive runtime dependency closure into `bootstrap_registry` in
    /// topological order.
    fn build_factory_closure(&mut self, factory_name: &str) -> Result<()> {
        let mut order = Vec::new();
        let mut state: HashMap<String, u8> = HashMap::new(); // 1 = visiting, 2 = done
        self.visit_closure(factory_name, &mut state, &mut order)?;

        for name in order {
            let def = &self.comp_map[&name];
            let parsed = &self.by_name[&name];

            let mut dep_owned: Vec<(Node, Edge)> = Vec::new();
            for imp in &def.imports {
                if let Some(c) = self.comp_map.get(imp) {
                    dep_owned.push((Node::Component(c.clone()), Edge::Dependency));
                } else if let Some(cap) = self.cap_map.get(imp) {
                    dep_owned.push((Node::Capability(cap.clone()), Edge::Dependency));
                }
            }
            for (inner, outer, pos) in &self.interceptor_edges {
                if outer == &name {
                    if let Some(c) = self.comp_map.get(inner) {
                        dep_owned.push((Node::Component(c.clone()), Edge::Interceptor(*pos)));
                    } else if let Some(cap) = self.cap_map.get(inner) {
                        dep_owned.push((Node::Capability(cap.clone()), Edge::Interceptor(*pos)));
                    }
                }
            }

            let dep_refs: Vec<(&Node, &Edge)> = dep_owned.iter().map(|(n, e)| (n, e)).collect();
            let spec = compose_parsed_component(
                parsed,
                def,
                &dep_refs,
                self.bootstrap_registry,
                self.capability_registry,
                &self.wit_by_name,
            )?;
            self.bootstrap_registry.register(spec);
            self.prebuilt.insert(name);
        }

        Ok(())
    }

    fn visit_closure(
        &mut self,
        name: &str,
        state: &mut HashMap<String, u8>,
        order: &mut Vec<String>,
    ) -> Result<()> {
        if self.cap_map.contains_key(name) || self.prebuilt.contains(name) {
            return Ok(());
        }
        match state.get(name).copied() {
            Some(2) => return Ok(()),
            Some(1) => bail!("Circular dependency detected involving '{name}'"),
            _ => {}
        }
        state.insert(name.to_string(), 1);

        if !self.intercepted_caps.is_empty()
            && let Some(parsed) = self.by_name.get(name)
            && let Some(def) = self.comp_map.get_mut(name)
        {
            rewrite_capability_imports(def, &parsed.imports, &self.intercepted_caps);
        }

        let mut deps: Vec<String> = self
            .comp_map
            .get(name)
            .map(|c| c.imports.clone())
            .unwrap_or_default();
        for (inner, outer, _) in &self.interceptor_edges {
            if outer == name {
                deps.push(inner.clone());
            }
        }

        for dep in deps {
            self.visit_closure(&dep, state, order)?;
        }

        state.insert(name.to_string(), 2);
        order.push(name.to_string());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composition::interceptor::CapabilityChain;
    use crate::composition::wit::PackageMetadata;
    use crate::types::default_scope;

    fn dummy_parsed() -> Arc<ParsedComponent> {
        Arc::new(ParsedComponent {
            bytes: Arc::from([]),
            metadata: PackageMetadata {
                namespace: None,
                name: None,
            },
            imports: Vec::new(),
            exports: Vec::new(),
            functions: HashMap::new(),
            wit: None,
        })
    }

    fn comp(name: &str, uri: &str, imports: &[&str]) -> ComponentDefinition {
        ComponentDefinition {
            name: name.to_string(),
            uri: uri.to_string(),
            scope: default_scope(),
            imports: imports.iter().map(|s| (*s).to_string()).collect(),
            interceptors: Vec::new(),
            config: HashMap::new(),
            labels: HashMap::new(),
        }
    }

    #[test]
    fn ready_factory_depth_checks_single_group_capability_interceptor_imports() {
        let resolvers = Arc::new(Resolvers::new(HashMap::new()));
        let bootstrap = BootstrapRegistry::default();
        let cap_reg = CapabilityRegistry::new(HashMap::new());
        let mut mat = Materializer::new(&resolvers, &bootstrap, &cap_reg, "factory.wasm");

        // Capability `cap` renamed to `_cap$0`, with single-group interceptor head named `cap`
        // that imports an unmaterialized factory-built component `factory-dep`.
        mat.cap_map.insert(
            "_cap$0".to_string(),
            CapabilityDefinition {
                name: "_cap$0".to_string(),
                kind: "test".to_string(),
                scope: default_scope(),
                labels: HashMap::new(),
                properties: HashMap::new(),
            },
        );
        mat.intercepted_caps.insert(
            "cap".to_string(),
            InterceptedCapability {
                original_name: "cap".to_string(),
                base_name: "_cap$0".to_string(),
                chains: vec![CapabilityChain {
                    head_name: "cap".to_string(),
                    head_exports: Vec::new(),
                }],
                chain_node_names: HashSet::from(["cap".to_string()]),
            },
        );
        mat.interceptor_edges
            .push(("_cap$0".to_string(), "cap".to_string(), 0));

        // `cap` (interceptor head) imports `factory-dep`, which is not yet materialized.
        mat.comp_map
            .insert("cap".to_string(), comp("cap", "ic.wasm", &["factory-dep"]));
        mat.by_name.insert("cap".to_string(), dummy_parsed());
        mat.matched_targets.insert("cap".to_string());

        mat.comp_map.insert(
            "factory-dep".to_string(),
            comp("factory-dep", "factory:other", &[]),
        );

        // `my-fac` imports intercepted capability `cap`.
        mat.comp_map
            .insert("my-fac".to_string(), comp("my-fac", "fac.wasm", &["cap"]));
        mat.by_name.insert("my-fac".to_string(), dummy_parsed());
        mat.matched_targets.insert("my-fac".to_string());

        // Not ready while `factory-dep` has not been materialized yet.
        assert_eq!(mat.ready_factory_depth("my-fac"), None);

        // Once `factory-dep` is materialized and matched, `my-fac` becomes ready.
        mat.by_name
            .insert("factory-dep".to_string(), dummy_parsed());
        mat.matched_targets.insert("factory-dep".to_string());
        mat.factory_depth.insert("factory-dep".to_string(), 1);
        assert_eq!(mat.ready_factory_depth("my-fac"), Some(2));
    }
}
