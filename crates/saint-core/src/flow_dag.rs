//! Flow DAG validator — mirrors `packages/contracts/src/flow.ts` and
//! `apps/server/src/flow/flowDecision.ts` (cycle detection, edge references,
//! max nodes, and mandatory model + effort enforcement).

use std::collections::{HashMap, HashSet, VecDeque};

use saint_contracts::{ModelSelection, ModelSelectionEffortError, validate_model_selection_effort};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const FLOW_MAX_NODES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowNodeInput {
    pub id: String,
    pub role: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowEdgeInput {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowSpecInput {
    pub name: String,
    pub nodes: Vec<FlowNodeInput>,
    pub edges: Vec<FlowEdgeInput>,
    pub default_model_selection: ModelSelection,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FlowValidationError {
    #[error("Flow must contain between 1 and {FLOW_MAX_NODES} nodes (got {0}).")]
    InvalidNodeCount(usize),
    #[error("Duplicate flow node id: {0}")]
    DuplicateNodeId(String),
    #[error("Flow edge references unknown node: {0}")]
    UnknownEdgeNode(String),
    #[error("Flow contains a cycle involving node: {0}")]
    CycleDetected(String),
    #[error(transparent)]
    ModelEffort(#[from] ModelSelectionEffortError),
}

/// Validates the Flow DAG and returns topological node depths (0 = entry node).
pub fn validate_flow_dag(
    spec: &FlowSpecInput,
    requires_effort: impl Fn(&ModelSelection) -> bool,
) -> Result<HashMap<String, usize>, FlowValidationError> {
    if spec.nodes.is_empty() || spec.nodes.len() > FLOW_MAX_NODES {
        return Err(FlowValidationError::InvalidNodeCount(spec.nodes.len()));
    }

    validate_model_selection_effort(
        &spec.default_model_selection,
        requires_effort(&spec.default_model_selection),
        Some("Flow"),
    )?;

    let mut node_ids = HashSet::with_capacity(spec.nodes.len());
    let mut in_degree: HashMap<String, usize> = HashMap::with_capacity(spec.nodes.len());
    let mut adj: HashMap<String, Vec<String>> = HashMap::with_capacity(spec.nodes.len());

    for node in &spec.nodes {
        if !node_ids.insert(node.id.clone()) {
            return Err(FlowValidationError::DuplicateNodeId(node.id.clone()));
        }
        in_degree.insert(node.id.clone(), 0);
        adj.insert(node.id.clone(), Vec::new());

        if let Some(sel) = &node.model_selection {
            validate_model_selection_effort(
                sel,
                requires_effort(sel),
                Some(&format!("Node \"{}\"", node.id)),
            )?;
        }
    }

    for edge in &spec.edges {
        if !node_ids.contains(&edge.from) {
            return Err(FlowValidationError::UnknownEdgeNode(edge.from.clone()));
        }
        if !node_ids.contains(&edge.to) {
            return Err(FlowValidationError::UnknownEdgeNode(edge.to.clone()));
        }
        adj.get_mut(&edge.from).unwrap().push(edge.to.clone());
        *in_degree.get_mut(&edge.to).unwrap() += 1;
    }

    let mut queue = VecDeque::new();
    let mut depths: HashMap<String, usize> = HashMap::with_capacity(spec.nodes.len());
    for (id, &deg) in &in_degree {
        if deg == 0 {
            queue.push_back(id.clone());
            depths.insert(id.clone(), 0);
        }
    }

    let mut visited = 0usize;
    while let Some(current) = queue.pop_front() {
        visited += 1;
        let current_depth = depths[&current];
        if let Some(neighbors) = adj.get(&current) {
            for next in neighbors {
                let next_depth = depths.entry(next.clone()).or_insert(0);
                if current_depth + 1 > *next_depth {
                    *next_depth = current_depth + 1;
                }
                let deg = in_degree.get_mut(next).unwrap();
                *deg -= 1;
                if *deg == 0 {
                    queue.push_back(next.clone());
                }
            }
        }
    }

    if visited != spec.nodes.len() {
        let cyclic = in_degree
            .into_iter()
            .find_map(|(id, deg)| (deg > 0).then_some(id))
            .unwrap_or_else(|| "unknown".to_string());
        return Err(FlowValidationError::CycleDetected(cyclic));
    }

    Ok(depths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use saint_contracts::ProviderKind;
    use serde_json::{Map, Value};

    fn valid_selection() -> ModelSelection {
        let mut opts = Map::new();
        opts.insert("reasoningEffort".to_string(), Value::String("high".to_string()));
        ModelSelection {
            provider: ProviderKind::Codex,
            instance_id: None,
            model: "gpt-5.4".to_string(),
            options: Some(opts),
            supports_auto_mode: None,
        }
    }

    #[test]
    fn computes_depths_for_valid_dag_and_rejects_cycles() {
        let spec = FlowSpecInput {
            name: "Audit".to_string(),
            nodes: vec![
                FlowNodeInput {
                    id: "plan".to_string(),
                    role: "Planner".to_string(),
                    prompt: "Plan".to_string(),
                    model_selection: None,
                },
                FlowNodeInput {
                    id: "build".to_string(),
                    role: "Builder".to_string(),
                    prompt: "Build".to_string(),
                    model_selection: None,
                },
            ],
            edges: vec![FlowEdgeInput {
                from: "plan".to_string(),
                to: "build".to_string(),
            }],
            default_model_selection: valid_selection(),
        };
        let depths = validate_flow_dag(&spec, |_| true).expect("valid dag");
        assert_eq!(depths.get("plan"), Some(&0));
        assert_eq!(depths.get("build"), Some(&1));

        let mut cyclic = spec.clone();
        cyclic.edges.push(FlowEdgeInput {
            from: "build".to_string(),
            to: "plan".to_string(),
        });
        assert!(matches!(
            validate_flow_dag(&cyclic, |_| true),
            Err(FlowValidationError::CycleDetected(_))
        ));
    }

    #[test]
    fn rejects_flow_missing_effort() {
        let spec = FlowSpecInput {
            name: "NoEffort".to_string(),
            nodes: vec![FlowNodeInput {
                id: "step".to_string(),
                role: "Worker".to_string(),
                prompt: "Do it".to_string(),
                model_selection: None,
            }],
            edges: vec![],
            default_model_selection: ModelSelection {
                provider: ProviderKind::Codex,
                instance_id: None,
                model: "gpt-5.4".to_string(),
                options: None,
                supports_auto_mode: None,
            },
        };
        assert!(matches!(
            validate_flow_dag(&spec, |_| true),
            Err(FlowValidationError::ModelEffort(
                ModelSelectionEffortError::MissingEffort { .. }
            ))
        ));
    }
}
