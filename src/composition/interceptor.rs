//! Pure interceptor matching, finiteness validation, advice expansion, and
//! component/capability name takeover.

use anyhow::{Result, bail};
use std::collections::{BTreeSet, HashMap, HashSet};

use super::composer::select_export;
use crate::config::processor::wit_references;
use crate::selector::Selector;
use crate::types::{
    CapabilityDefinition, ComponentDefinition, Export, Import, InterceptorDefinition, default_scope,
};

/// OCI URI of the advice wrapper factory component.
pub(crate) const INTERCEPTOR_FACTORY: &str =
    "oci://ghcr.io/modulewise/component/interceptor-factory:0.1.0";

/// Whether `exports` includes the advice interface (`composable:interceptor/advice`).
pub(crate) fn is_advice_exports(exports: &[Export]) -> bool {
    exports.iter().any(|export| {
        export.interface_name().is_some_and(|interface| {
            interface
                .as_str()
                .starts_with("composable:interceptor/advice")
        })
    })
}

/// Whether `name` is a synthetic interceptor-chain node (contains `$`).
pub(crate) fn is_synthetic_name(name: &str) -> bool {
    name.contains('$')
}

/// A compiled `[interceptor.*]` definition with its parsed selector,
/// transitive dependency closure, and match tracking.
#[derive(Debug, Clone)]
pub(crate) struct CompiledInterceptor {
    pub(crate) def: InterceptorDefinition,
    pub(crate) selector: Selector,
    /// Names of components and capabilities transitively reachable from this
    /// interceptor's own `imports` and `${wit(...)}` references.
    pub(crate) dep_closure: HashSet<String>,
    /// Whether `target` matched at least one candidate component or capability.
    pub(crate) matched: bool,
}

/// Compile `[interceptor.*]` definitions, parsing selectors and computing each
/// interceptor's dependency closure across the loaded definitions.
pub(crate) fn compile_interceptors(
    interceptors: Vec<InterceptorDefinition>,
    components: &[ComponentDefinition],
    capabilities: &[CapabilityDefinition],
) -> Result<Vec<CompiledInterceptor>> {
    let comp_map: HashMap<&str, &ComponentDefinition> =
        components.iter().map(|c| (c.name.as_str(), c)).collect();
    let cap_names: HashSet<&str> = capabilities.iter().map(|c| c.name.as_str()).collect();

    let mut compiled = Vec::with_capacity(interceptors.len());
    for def in interceptors {
        let selector = Selector::parse(&def.target).map_err(|e| {
            anyhow::anyhow!(
                "Interceptor '{}' has invalid target selector '{}': {e}",
                def.name,
                def.target
            )
        })?;
        let dep_closure = compute_dependency_closure(&def, &comp_map, &cap_names);
        compiled.push(CompiledInterceptor {
            def,
            selector,
            dep_closure,
            matched: false,
        });
    }
    Ok(compiled)
}

fn compute_dependency_closure(
    interceptor: &InterceptorDefinition,
    comp_map: &HashMap<&str, &ComponentDefinition>,
    cap_names: &HashSet<&str>,
) -> HashSet<String> {
    let mut visited = HashSet::new();
    let mut stack: Vec<String> = Vec::new();

    for imp in &interceptor.imports {
        stack.push(imp.clone());
    }
    for wit_ref in wit_references(&interceptor.config) {
        stack.push(wit_ref.to_string());
    }
    if let Some(factory_name) = interceptor.uri.strip_prefix("factory:") {
        stack.push(factory_name.to_string());
    }

    while let Some(name) = stack.pop() {
        if !visited.insert(name.clone()) {
            continue;
        }
        if cap_names.contains(name.as_str()) {
            continue;
        }
        if let Some(comp) = comp_map.get(name.as_str()) {
            for imp in &comp.imports {
                stack.push(imp.clone());
            }
            for ic in &comp.interceptors {
                stack.push(ic.clone());
            }
            for wit_ref in wit_references(&comp.config) {
                stack.push(wit_ref.to_string());
            }
            if let Some(factory_name) = comp.uri.strip_prefix("factory:") {
                stack.push(factory_name.to_string());
            }
        }
    }

    visited
}

/// Evaluate all compiled `[interceptor.*]` selectors against one candidate
/// (component or capability). Returns matching interceptor indices sorted by
/// ascending `precedence` (lower = closer to target / innermost), preserving
/// config order for ties.
///
/// Errors if a matching interceptor would wrap a definition within its own
/// dependency closure.
pub(crate) fn match_candidate(
    candidate_name: &str,
    selectable: &HashMap<String, Option<String>>,
    interceptors: &mut [CompiledInterceptor],
) -> Result<Vec<usize>> {
    let mut matched = Vec::new();
    for (idx, ic) in interceptors.iter_mut().enumerate() {
        if ic.selector.matches(selectable) {
            if ic.dep_closure.contains(candidate_name) {
                bail!(
                    "Interceptor '{}' cannot target '{}', which is in its own dependency closure",
                    ic.def.name,
                    candidate_name
                );
            }
            ic.matched = true;
            matched.push(idx);
        }
    }
    matched.sort_by_key(|&idx| (interceptors[idx].def.precedence, idx));
    Ok(matched)
}

/// One step in an interception chain (either from `[component].interceptors` or
/// from a matched `[interceptor.*]`), ordered innermost-first.
#[derive(Debug, Clone)]
pub(crate) struct InterceptorStep {
    pub(crate) source_name: String,
    pub(crate) uri: String,
    pub(crate) imports: Vec<String>,
    pub(crate) config: HashMap<String, serde_json::Value>,
    pub(crate) patterns: Vec<String>,
    pub(crate) is_advice: bool,
}

/// Result of expanding an interception chain around a target component.
#[derive(Debug)]
pub(crate) struct ComponentChainExpansion {
    /// New internal base name assigned to the original component (`_<name>$0`).
    pub(crate) base_name: String,
    /// Newly generated component definitions (ready clones, or advice +
    /// per-target interceptor-factory + wrapper nodes).
    pub(crate) components: Vec<ComponentDefinition>,
    /// Interceptor edges `(inner_name, outer_name, position)` to add to the
    /// final graph.
    pub(crate) edges: Vec<(String, String, i32)>,
    /// Whether any step was an advice interceptor (and therefore references
    /// `interceptor_factory_uri`).
    pub(crate) used_advice: bool,
}

/// Expand `steps` (innermost-first) around `original` using name takeover.
///
/// `original` is renamed in place to `_<name>$0`; its `labels` and `scope`
/// move to the outermost wrapper taking over `<name>`, and its `interceptors`
/// list is cleared.
pub(crate) fn expand_component_chain(
    original: &mut ComponentDefinition,
    steps: &[InterceptorStep],
    interceptor_factory_uri: &str,
) -> Result<ComponentChainExpansion> {
    let original_name = original.name.clone();
    let original_labels = std::mem::take(&mut original.labels);
    let original_scope = std::mem::replace(&mut original.scope, default_scope());
    original.interceptors.clear();

    let base_name = format!("_{original_name}$0");
    original.name = base_name.clone();

    let mut prev_name = base_name.clone();
    let mut new_components = Vec::new();
    let mut new_edges = Vec::new();
    let mut used_advice = false;

    for (pos, step) in steps.iter().enumerate() {
        let is_outermost = pos == steps.len() - 1;
        let step_name = if is_outermost {
            original_name.clone()
        } else {
            format!("_{original_name}${}", pos + 1)
        };
        let step_labels = if is_outermost {
            original_labels.clone()
        } else {
            HashMap::new()
        };
        let step_scope = if is_outermost {
            original_scope.clone()
        } else {
            default_scope()
        };

        if step.is_advice {
            used_advice = true;
            let advice_name = format!("_{original_name}$advice{}", pos + 1);
            let factory_name = format!("_{original_name}$factory{}", pos + 1);

            new_components.push(ComponentDefinition {
                name: advice_name.clone(),
                uri: step.uri.clone(),
                scope: default_scope(),
                imports: step.imports.clone(),
                interceptors: Vec::new(),
                config: step.config.clone(),
                labels: HashMap::new(),
            });

            let mut factory_config = HashMap::from([(
                "wit".to_string(),
                serde_json::Value::String(format!("${{wit({base_name})}}")),
            )]);
            if !step.patterns.is_empty() {
                factory_config.insert(
                    "patterns".to_string(),
                    serde_json::Value::String(step.patterns.join(",")),
                );
            }
            new_components.push(ComponentDefinition {
                name: factory_name.clone(),
                uri: interceptor_factory_uri.to_string(),
                scope: default_scope(),
                imports: Vec::new(),
                interceptors: Vec::new(),
                config: factory_config,
                labels: HashMap::new(),
            });

            new_components.push(ComponentDefinition {
                name: step_name.clone(),
                uri: format!("factory:{factory_name}"),
                scope: step_scope,
                imports: vec![advice_name],
                interceptors: Vec::new(),
                config: HashMap::new(),
                labels: step_labels,
            });
            new_edges.push((prev_name, step_name.clone(), pos as i32));
        } else {
            if !step.patterns.is_empty() {
                bail!(
                    "Interceptor '{}' specifies 'patterns', which is only supported for advice interceptors",
                    step.source_name
                );
            }
            new_components.push(ComponentDefinition {
                name: step_name.clone(),
                uri: step.uri.clone(),
                scope: step_scope,
                imports: step.imports.clone(),
                interceptors: Vec::new(),
                config: step.config.clone(),
                labels: step_labels,
            });
            new_edges.push((prev_name, step_name.clone(), pos as i32));
        }

        prev_name = step_name;
    }

    Ok(ComponentChainExpansion {
        base_name,
        components: new_components,
        edges: new_edges,
        used_advice,
    })
}

/// One interceptor chain wrapping a subset of a capability's interfaces.
#[derive(Debug, Clone)]
pub(crate) struct CapabilityChain {
    /// Name of the outermost component node for this interface group.
    pub(crate) head_name: String,
    /// Exports of the outermost interceptor in this chain.
    pub(crate) head_exports: Vec<Export>,
}

/// Metadata recorded when a capability is intercepted via name takeover, used
/// to route each importer to the right chain head(s) or directly to `_<cap>$0`.
#[derive(Debug, Clone)]
pub(crate) struct InterceptedCapability {
    pub(crate) original_name: String,
    pub(crate) base_name: String,
    pub(crate) chains: Vec<CapabilityChain>,
    /// All synthetic component names belonging to this capability's chain(s)
    /// (so they are never rewritten themselves).
    pub(crate) chain_node_names: HashSet<String>,
}

/// Result of expanding matched interceptors around a capability.
#[derive(Debug)]
pub(crate) struct CapabilityChainExpansion {
    pub(crate) components: Vec<ComponentDefinition>,
    pub(crate) edges: Vec<(String, String, i32)>,
    pub(crate) info: InterceptedCapability,
}

/// Expand matched interceptors around a capability whose name has already been
/// renamed from `original_name` to `base_name` (`_<name>$0`).
///
/// Interceptors are grouped by the capability interfaces they export:
/// - Single group (typical): one chain `_<cap>$0 -> ... -> <cap>`.
/// - Multiple disjoint interface groups: one chain per group rooted at
///   `_<cap>$0`, with heads named `_<cap>$g0`, `_<cap>$g1`, etc.
pub(crate) fn expand_capability_chains(
    original_name: &str,
    base_name: &str,
    cap_scope: &str,
    cap_interfaces: &[String],
    steps_with_exports: &[(InterceptorStep, Vec<Export>)],
) -> Result<CapabilityChainExpansion> {
    // Validate each step and identify which capability interfaces it exports.
    let mut step_ifaces: Vec<Vec<usize>> = Vec::with_capacity(steps_with_exports.len());
    for (step, exports) in steps_with_exports {
        if step.is_advice {
            bail!(
                "Advice interceptor '{}' cannot target capability '{}' (only typed interceptors are supported on capabilities)",
                step.source_name,
                original_name
            );
        }
        if !step.patterns.is_empty() {
            bail!(
                "Interceptor '{}' specifies 'patterns', which is only supported for advice interceptors",
                step.source_name
            );
        }
        let matching: Vec<usize> = cap_interfaces
            .iter()
            .enumerate()
            .filter_map(|(idx, cap_iface)| {
                let matched = exports.iter().any(|export| {
                    export.interface_name().is_some_and(|exp| {
                        wac_graph::types::are_semver_compatible(cap_iface, exp.as_str())
                    })
                });
                matched.then_some(idx)
            })
            .collect();
        if matching.is_empty() {
            bail!(
                "Interceptor '{}' does not export any interface provided by capability '{}'",
                step.source_name,
                original_name
            );
        }
        step_ifaces.push(matching);
    }

    // Group steps by their exact matched capability interface set, preserving
    // precedence order within each group. Disjoint groups become independent
    // chains rooted at `base_name`; partially overlapping (non-equal,
    // non-disjoint) interface sets cannot be cleanly chained or routed and are
    // rejected with a clear error.
    let mut groups: Vec<(BTreeSet<usize>, Vec<usize>)> = Vec::new();
    for (step_idx, ifaces) in step_ifaces.into_iter().enumerate() {
        let iface_set: BTreeSet<usize> = ifaces.into_iter().collect();
        if let Some((_, members)) = groups
            .iter_mut()
            .find(|(g_ifaces, _)| *g_ifaces == iface_set)
        {
            members.push(step_idx);
            continue;
        }
        if let Some((_, other_members)) = groups
            .iter()
            .find(|(g_ifaces, _)| !g_ifaces.is_disjoint(&iface_set))
        {
            let other_name = &steps_with_exports[other_members[0]].0.source_name;
            let this_name = &steps_with_exports[step_idx].0.source_name;
            bail!(
                "Interceptors '{other_name}' and '{this_name}' export overlapping but different interface sets for capability '{original_name}'"
            );
        }
        groups.push((iface_set, vec![step_idx]));
    }

    let single_group = groups.len() == 1;
    let mut new_components = Vec::new();
    let mut new_edges = Vec::new();
    let mut chains = Vec::new();
    let mut chain_node_names = HashSet::new();

    for (group_idx, (_, member_indices)) in groups.into_iter().enumerate() {
        let mut prev_name = base_name.to_string();
        let mut head_exports = Vec::new();
        let mut head_name = String::new();

        for (pos, &step_idx) in member_indices.iter().enumerate() {
            let (step, exports) = &steps_with_exports[step_idx];
            let is_outermost = pos == member_indices.len() - 1;
            let node_name = if single_group {
                if is_outermost {
                    original_name.to_string()
                } else {
                    format!("_{original_name}${}", pos + 1)
                }
            } else if is_outermost {
                format!("_{original_name}$g{group_idx}")
            } else {
                format!("_{original_name}$g{group_idx}_{}", pos + 1)
            };
            let node_scope = if is_outermost {
                cap_scope.to_string()
            } else {
                default_scope()
            };

            new_components.push(ComponentDefinition {
                name: node_name.clone(),
                uri: step.uri.clone(),
                scope: node_scope,
                imports: step.imports.clone(),
                interceptors: Vec::new(),
                config: step.config.clone(),
                labels: HashMap::new(),
            });
            new_edges.push((prev_name, node_name.clone(), pos as i32));
            chain_node_names.insert(node_name.clone());

            prev_name = node_name.clone();
            if is_outermost {
                head_name = node_name;
                head_exports = exports.clone();
            }
        }

        chains.push(CapabilityChain {
            head_name,
            head_exports,
        });
    }

    let info = InterceptedCapability {
        original_name: original_name.to_string(),
        base_name: base_name.to_string(),
        chains,
        chain_node_names,
    };
    Ok(CapabilityChainExpansion {
        components: new_components,
        edges: new_edges,
        info,
    })
}

/// Rewrite a component's `imports` for any intercepted capability:
/// - Keep/route to each capability chain head that satisfies at least one of
///   the component's parsed `imports`.
/// - Bypass directly to `_<cap>$0` when none of the capability's interceptor
///   chains satisfy any of the component's parsed `imports` (for example, an
///   importer that only imports `wasi:http/types` while `wasi:http/client` is
///   intercepted).
pub(crate) fn rewrite_capability_imports(
    def: &mut ComponentDefinition,
    parsed_imports: &[Import],
    intercepted_caps: &HashMap<String, InterceptedCapability>,
) {
    if intercepted_caps.is_empty() || def.imports.is_empty() {
        return;
    }

    let mut rewritten = Vec::with_capacity(def.imports.len());
    for imp_name in &def.imports {
        let Some(cap) = intercepted_caps.get(imp_name) else {
            rewritten.push(imp_name.clone());
            continue;
        };
        if cap.chain_node_names.contains(&def.name) {
            rewritten.push(imp_name.clone());
            continue;
        }
        let matching_heads: Vec<&str> = cap
            .chains
            .iter()
            .filter(|chain| {
                parsed_imports.iter().any(|imp| {
                    select_export(imp, Some(&cap.original_name), &chain.head_exports).is_some()
                })
            })
            .map(|chain| chain.head_name.as_str())
            .collect();

        if matching_heads.is_empty() {
            if !rewritten.contains(&cap.base_name) {
                rewritten.push(cap.base_name.clone());
            }
        } else {
            for head in matching_heads {
                let head = head.to_string();
                if !rewritten.contains(&head) {
                    rewritten.push(head);
                }
            }
        }
    }
    def.imports = rewritten;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Interface, InterfaceName};

    fn export_iface(name: &str) -> Export {
        Export {
            name: name.to_string(),
            interface: Some(Interface {
                name: Some(InterfaceName::parse(name).unwrap()),
            }),
        }
    }

    fn import_iface(name: &str) -> Import {
        Import {
            name: name.to_string(),
            interface: Some(Interface {
                name: Some(InterfaceName::parse(name).unwrap()),
            }),
        }
    }

    fn comp(name: &str, imports: &[&str]) -> ComponentDefinition {
        ComponentDefinition {
            name: name.to_string(),
            uri: format!("{name}.wasm"),
            scope: default_scope(),
            imports: imports.iter().map(|s| (*s).to_string()).collect(),
            interceptors: Vec::new(),
            config: HashMap::new(),
            labels: HashMap::new(),
        }
    }

    fn cap(name: &str, kind: &str) -> CapabilityDefinition {
        CapabilityDefinition {
            name: name.to_string(),
            kind: kind.to_string(),
            scope: default_scope(),
            labels: HashMap::new(),
            properties: HashMap::new(),
        }
    }

    fn ic(name: &str, target: &str, imports: &[&str], precedence: i32) -> InterceptorDefinition {
        InterceptorDefinition {
            name: name.to_string(),
            uri: format!("{name}.wasm"),
            target: target.to_string(),
            imports: imports.iter().map(|s| (*s).to_string()).collect(),
            precedence,
            config: HashMap::new(),
            patterns: Vec::new(),
        }
    }

    #[test]
    fn match_candidate_orders_by_precedence_and_preserves_ties() {
        let mut compiled = compile_interceptors(
            vec![
                ic("high", "name=svc", &[], 20),
                ic("tie-first", "name=svc", &[], 10),
                ic("low", "name=svc", &[], -5),
                ic("tie-second", "name=svc", &[], 10),
            ],
            &[comp("svc", &[])],
            &[],
        )
        .unwrap();

        let selectable = HashMap::from([("name".to_string(), Some("svc".to_string()))]);
        let matched = match_candidate("svc", &selectable, &mut compiled).unwrap();
        let names: Vec<&str> = matched
            .iter()
            .map(|&i| compiled[i].def.name.as_str())
            .collect();
        assert_eq!(names, ["low", "tie-first", "tie-second", "high"]);
        assert!(compiled.iter().all(|c| c.matched));
    }

    #[test]
    fn match_candidate_rejects_target_in_dependency_closure() {
        let components = vec![comp("helper", &["leaf"]), comp("leaf", &[])];
        let mut compiled = compile_interceptors(
            vec![ic("wrap-leaf", "name=leaf", &["helper"], 0)],
            &components,
            &[],
        )
        .unwrap();

        let selectable = HashMap::from([("name".to_string(), Some("leaf".to_string()))]);
        let err = match_candidate("leaf", &selectable, &mut compiled)
            .unwrap_err()
            .to_string();
        assert!(err.contains("own dependency closure"), "{err}");
    }

    #[test]
    fn expand_component_chain_preserves_labels_on_outermost_and_expands_advice() {
        let mut target = comp("greeter", &["dep"]);
        target.labels.insert("mcp".to_string(), "true".to_string());
        let steps = vec![
            InterceptorStep {
                source_name: "ready".to_string(),
                uri: "ready.wasm".to_string(),
                imports: vec!["otel".to_string()],
                config: HashMap::new(),
                patterns: Vec::new(),
                is_advice: false,
            },
            InterceptorStep {
                source_name: "logger".to_string(),
                uri: "logger.wasm".to_string(),
                imports: vec!["stdout".to_string()],
                config: HashMap::new(),
                patterns: vec!["greet*".to_string()],
                is_advice: true,
            },
        ];

        let expanded = expand_component_chain(&mut target, &steps, "factory.wasm").unwrap();
        assert_eq!(target.name, "_greeter$0");
        assert!(target.labels.is_empty());
        assert!(expanded.used_advice);

        let by_name: HashMap<&str, &ComponentDefinition> = expanded
            .components
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();
        assert_eq!(by_name["_greeter$1"].uri, "ready.wasm");
        assert!(by_name["_greeter$1"].labels.is_empty());

        assert_eq!(by_name["_greeter$advice2"].uri, "logger.wasm");
        assert_eq!(by_name["_greeter$advice2"].imports, ["stdout"]);

        assert_eq!(by_name["_greeter$factory2"].uri, "factory.wasm");
        assert_eq!(
            by_name["_greeter$factory2"].config["wit"],
            serde_json::json!("${wit(_greeter$0)}")
        );
        assert_eq!(
            by_name["_greeter$factory2"].config["patterns"],
            serde_json::json!("greet*")
        );

        let outer = by_name["greeter"];
        assert_eq!(outer.uri, "factory:_greeter$factory2");
        assert_eq!(outer.imports, ["_greeter$advice2"]);
        assert_eq!(outer.labels.get("mcp").map(String::as_str), Some("true"));

        assert_eq!(
            expanded.edges,
            vec![
                ("_greeter$0".to_string(), "_greeter$1".to_string(), 0),
                ("_greeter$1".to_string(), "greeter".to_string(), 1),
            ]
        );
    }

    #[test]
    fn capability_bypass_rewrites_types_only_importer_to_base_capability() {
        let cap_interfaces = vec![
            "wasi:http/client@0.3.0".to_string(),
            "wasi:http/types@0.3.0".to_string(),
        ];
        let step = InterceptorStep {
            source_name: "http-trace".to_string(),
            uri: "http-trace.wasm".to_string(),
            imports: vec!["otel".to_string()],
            config: HashMap::new(),
            patterns: Vec::new(),
            is_advice: false,
        };
        let expanded = expand_capability_chains(
            "http",
            "_http$0",
            "any",
            &cap_interfaces,
            &[(step, vec![export_iface("wasi:http/client@0.3.0")])],
        )
        .unwrap();
        assert_eq!(expanded.components.len(), 1);
        assert_eq!(expanded.components[0].name, "http");
        assert_eq!(
            expanded.edges,
            vec![("_http$0".to_string(), "http".to_string(), 0)]
        );

        let caps = HashMap::from([("http".to_string(), expanded.info)]);

        let mut fetcher = comp("fetcher", &["http"]);
        rewrite_capability_imports(
            &mut fetcher,
            &[
                import_iface("wasi:http/client@0.3.0"),
                import_iface("wasi:http/types@0.3.0"),
            ],
            &caps,
        );
        assert_eq!(fetcher.imports, ["http"]);

        let mut types_only = comp("types-only", &["http"]);
        rewrite_capability_imports(
            &mut types_only,
            &[import_iface("wasi:http/types@0.3.0")],
            &caps,
        );
        assert_eq!(types_only.imports, ["_http$0"]);
    }

    #[test]
    fn advice_on_capability_is_rejected() {
        let step = InterceptorStep {
            source_name: "bad-advice".to_string(),
            uri: "advice.wasm".to_string(),
            imports: Vec::new(),
            config: HashMap::new(),
            patterns: Vec::new(),
            is_advice: true,
        };
        let err = expand_capability_chains(
            "http",
            "_http$0",
            "any",
            &["wasi:http/client@0.3.0".to_string()],
            &[(
                step,
                vec![export_iface("composable:interceptor/advice@0.1.0")],
            )],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("Advice interceptor 'bad-advice' cannot target capability 'http'"),
            "{err}"
        );
    }

    #[test]
    fn capability_selectable_includes_name_type_exports_and_labels() {
        let mut c = cap("http", "wasi:http");
        c.labels.insert("tier".to_string(), "outbound".to_string());
        let selectable = c.to_selectable(&[
            "wasi:http/client@0.3.0".to_string(),
            "wasi:http/types@0.3.0".to_string(),
        ]);
        assert!(
            Selector::parse(
                "type=wasi:http,labels.tier=outbound,exports contains wasi:http/client"
            )
            .unwrap()
            .matches(&selectable)
        );
    }

    #[test]
    fn partially_overlapping_capability_interceptors_are_rejected() {
        let cap_interfaces = vec![
            "test:cap/a@0.1.0".to_string(),
            "test:cap/b@0.1.0".to_string(),
        ];
        let make_step = |name: &str| InterceptorStep {
            source_name: name.to_string(),
            uri: format!("{name}.wasm"),
            imports: Vec::new(),
            config: HashMap::new(),
            patterns: Vec::new(),
            is_advice: false,
        };
        let err = expand_capability_chains(
            "cap",
            "_cap$0",
            "any",
            &cap_interfaces,
            &[
                (make_step("ic-a"), vec![export_iface("test:cap/a@0.1.0")]),
                (make_step("ic-b"), vec![export_iface("test:cap/b@0.1.0")]),
                (
                    make_step("ic-ab"),
                    vec![
                        export_iface("test:cap/a@0.1.0"),
                        export_iface("test:cap/b@0.1.0"),
                    ],
                ),
            ],
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("overlapping but different interface sets for capability 'cap'"),
            "{err}"
        );
    }

    #[test]
    fn disjoint_multi_interface_capability_interceptors_create_separate_chains() {
        let cap_interfaces = vec![
            "test:cap/a@0.1.0".to_string(),
            "test:cap/b@0.1.0".to_string(),
        ];
        let make_step = |name: &str| InterceptorStep {
            source_name: name.to_string(),
            uri: format!("{name}.wasm"),
            imports: Vec::new(),
            config: HashMap::new(),
            patterns: Vec::new(),
            is_advice: false,
        };
        let expanded = expand_capability_chains(
            "cap",
            "_cap$0",
            "any",
            &cap_interfaces,
            &[
                (make_step("ic-a"), vec![export_iface("test:cap/a@0.1.0")]),
                (make_step("ic-b"), vec![export_iface("test:cap/b@0.1.0")]),
            ],
        )
        .unwrap();

        assert_eq!(expanded.info.chains.len(), 2);
        assert_eq!(expanded.info.chains[0].head_name, "_cap$g0");
        assert_eq!(expanded.info.chains[1].head_name, "_cap$g1");
        assert_eq!(
            expanded.edges,
            vec![
                ("_cap$0".to_string(), "_cap$g0".to_string(), 0),
                ("_cap$0".to_string(), "_cap$g1".to_string(), 0),
            ]
        );
    }
}
