use anyhow::Result;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use std::collections::HashMap;
use std::ops::{Index, IndexMut};

use crate::config::processor::wit_references;
use crate::types::{CapabilityDefinition, ComponentDefinition};

/// Directed graph of component and capability definitions
/// with dependency and interceptor edges.
pub struct ComponentGraph {
    graph: DiGraph<Node, Edge>,
    node_map: HashMap<String, NodeIndex>,
}

impl ComponentGraph {
    /// Create a graph from materialized definitions where all
    /// `[component].interceptors` and `[interceptor.*]` chains (on both
    /// components and capabilities) have already been expanded into concrete
    /// definitions and explicit `interceptor_edges` `(inner, outer, position)`.
    pub(crate) fn build(
        component_definitions: &[ComponentDefinition],
        capability_definitions: &[CapabilityDefinition],
        interceptor_edges: &[(String, String, i32)],
    ) -> Result<Self> {
        let mut graph = DiGraph::<Node, Edge>::new();
        let mut node_map = HashMap::<String, NodeIndex>::new();

        for definition in capability_definitions {
            let index = graph.add_node(Node::Capability(definition.clone()));
            node_map.insert(definition.name.clone(), index);
        }

        for definition in component_definitions {
            let index = graph.add_node(Node::Component(definition.clone()));
            node_map.insert(definition.name.clone(), index);
        }

        for (inner, outer, position) in interceptor_edges {
            let inner_index = node_map.get(inner).copied().ok_or_else(|| {
                anyhow::anyhow!("Interceptor edge source '{inner}' is not in the graph")
            })?;
            let outer_index = node_map.get(outer).copied().ok_or_else(|| {
                anyhow::anyhow!("Interceptor edge target '{outer}' is not in the graph")
            })?;
            graph.update_edge(inner_index, outer_index, Edge::Interceptor(*position));
        }

        for definition in component_definitions {
            let importer_index = node_map[&definition.name];

            for exporter_name in &definition.imports {
                if let Some(exporter_index) = node_map.get(exporter_name).copied() {
                    graph.update_edge(exporter_index, importer_index, Edge::Dependency);
                } else {
                    tracing::warn!(
                        "Component '{}' imports '{}', which is not defined.",
                        definition.name,
                        exporter_name
                    );
                }
            }

            if let Some(factory_name) = definition.uri.strip_prefix("factory:") {
                let factory_index = node_map.get(factory_name).copied().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Component '{}' references factory '{}', which is not defined.",
                        definition.name,
                        factory_name
                    )
                })?;
                graph.update_edge(factory_index, importer_index, Edge::Factory);
            }

            add_wit_edges(&mut graph, &node_map, importer_index, definition)?;
        }

        if let Err(cycle) = petgraph::algo::toposort(&graph, None) {
            let node_name = match &graph[cycle.node_id()] {
                Node::Component(def) => &def.name,
                Node::Capability(def) => &def.name,
            };
            return Err(anyhow::anyhow!(
                "Circular dependency detected involving '{node_name}'"
            ));
        }

        Ok(Self { graph, node_map })
    }

    /// Write the graph to a DOT file.
    pub fn write_dot_file<P: AsRef<std::path::Path>>(&self, path: P) -> Result<()> {
        let dot_content = self.dot();
        std::fs::write(path, dot_content)
            .map_err(|e| anyhow::anyhow!("Failed to write DOT file: {e}"))?;
        Ok(())
    }

    pub fn nodes(&self) -> impl Iterator<Item = &petgraph::graph::Node<Node>> {
        self.graph.raw_nodes().iter()
    }

    pub fn get_build_order(&self) -> Vec<NodeIndex> {
        petgraph::algo::toposort(&self.graph, None).unwrap()
    }

    pub fn get_node_index(&self, name: &str) -> Option<NodeIndex> {
        self.node_map.get(name).copied()
    }

    pub fn get_dependencies(&self, index: NodeIndex) -> impl Iterator<Item = (NodeIndex, &Edge)> {
        self.graph
            .edges_directed(index, petgraph::Direction::Incoming)
            .map(|edge_ref| (edge_ref.source(), edge_ref.weight()))
            .filter(|(_, edge)| !matches!(edge, Edge::Factory | Edge::Wit))
    }

    fn dot(&self) -> String {
        let mut output = String::from("digraph ComponentGraph {\n");
        output.push_str("  rankdir=BT;\n");
        output.push_str("  node [fontname=\"Arial\", fontsize=10];\n");
        output.push_str("  edge [fontname=\"Arial\", fontsize=9];\n");

        for node_index in self.graph.node_indices() {
            let node = &self.graph[node_index];
            let node_attrs = match node {
                Node::Component(def) => {
                    let is_internal = def.name.starts_with('_');
                    let color = if is_internal { "yellow" } else { "lightblue" };
                    format!(
                        "[label=\"{}\", shape=box, fillcolor={color}, style=\"rounded,filled\"]",
                        def.name
                    )
                }
                Node::Capability(def) => {
                    format!(
                        "[label=\"{}\", shape=ellipse, fillcolor=orange, style=\"rounded,filled\"]",
                        def.name
                    )
                }
            };
            output.push_str(&format!("  {} {};\n", node_index.index(), node_attrs));
        }

        for edge_ref in self.graph.edge_references() {
            let edge_attrs = match edge_ref.weight() {
                Edge::Dependency => "[color=blue, style=solid]".to_string(),
                Edge::Interceptor(position) => {
                    format!("[color=red, style=dashed, label=\"interceptor: {position}\"]")
                }
                Edge::Factory => "[color=green, style=dotted, label=\"factory\"]".to_string(),
                Edge::Wit => "[color=purple, style=dotted, label=\"wit\"]".to_string(),
            };
            output.push_str(&format!(
                "  {} -> {} {};\n",
                edge_ref.source().index(),
                edge_ref.target().index(),
                edge_attrs
            ));
        }

        output.push_str("}\n");
        output
    }
}

impl std::fmt::Debug for ComponentGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct FlatNode<'a>(&'a Node);
        impl<'a> std::fmt::Debug for FlatNode<'a> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self.0 {
                    Node::Component(def) => std::fmt::Debug::fmt(def, f),
                    Node::Capability(def) => std::fmt::Debug::fmt(def, f),
                }
            }
        }

        let mut debug_struct = f.debug_struct("ComponentGraph");

        let nodes: Vec<_> = self
            .graph
            .raw_nodes()
            .iter()
            .map(|n| FlatNode(&n.weight))
            .collect();
        debug_struct.field("nodes", &nodes);

        let edges: Vec<String> = self
            .graph
            .edge_references()
            .map(|edge| {
                let source_node = &self.graph[edge.source()];
                let target_node = &self.graph[edge.target()];
                let source_name = match source_node {
                    Node::Component(def) => &def.name,
                    Node::Capability(def) => &def.name,
                };
                let target_name = match target_node {
                    Node::Component(def) => &def.name,
                    Node::Capability(def) => &def.name,
                };
                format!("{} -> {} ({:?})", source_name, target_name, edge.weight())
            })
            .collect();
        debug_struct.field("edges", &edges);
        debug_struct.finish()
    }
}

impl Index<NodeIndex> for ComponentGraph {
    type Output = Node;

    fn index(&self, index: NodeIndex) -> &Self::Output {
        &self.graph[index]
    }
}

impl IndexMut<NodeIndex> for ComponentGraph {
    fn index_mut(&mut self, index: NodeIndex) -> &mut Self::Output {
        &mut self.graph[index]
    }
}

// A component referenced in `${wit(...)}` must precede the referencing node.
// When the referenced component was intercepted and renamed to `_<name>$0`,
// link to `_<name>$0` directly since `${wit(...)}` does not depend on the
// target's interceptors.
fn add_wit_edges(
    graph: &mut DiGraph<Node, Edge>,
    node_map: &HashMap<String, NodeIndex>,
    user_index: NodeIndex,
    definition: &ComponentDefinition,
) -> Result<()> {
    for name in wit_references(&definition.config) {
        let base_name = format!("_{name}$0");
        let source_index = node_map
            .get(&base_name)
            .or_else(|| node_map.get(name))
            .copied()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Component '{}' has ${{wit({name})}}, but '{name}' is not a component in the graph",
                    definition.name
                )
            })?;
        graph.update_edge(source_index, user_index, Edge::Wit);
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub enum Node {
    Component(ComponentDefinition),
    Capability(CapabilityDefinition),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Edge {
    Dependency,
    Interceptor(i32), // Position in chain (0 = innermost)
    Factory,
    Wit, // The referencing config uses the referenced component's WIT
}
