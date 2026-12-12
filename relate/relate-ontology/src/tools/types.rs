//! Core resolved tool and scope vocabulary shared downward by `catalog` and `search`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use indexmap::IndexMap;
use ontology_graph_spec::model::tool::ToolParameter;
use ontology_graph_spec::model::types::ToolType;
use relate_core::Value as CoreValue;
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::bind::{build_input_schema, validate_and_bind_tool_args, ToolArgError};

/// Scope where an ontology tool is declared.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ToolScope {
    Model,
    Node(String),
    Relationship(String),
}

impl ToolScope {
    pub fn kind(&self) -> ToolScopeKind {
        match self {
            Self::Model => ToolScopeKind::Model,
            Self::Node(_) => ToolScopeKind::Node,
            Self::Relationship(_) => ToolScopeKind::Relationship,
        }
    }

    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Model => None,
            Self::Node(id) | Self::Relationship(id) => Some(id.as_str()),
        }
    }
}

impl fmt::Display for ToolScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.entity_id() {
            None => f.write_str(self.kind().as_str()),
            Some(id) => write!(f, "{}:{id}", self.kind()),
        }
    }
}

/// Discriminant for [`ToolScope`] used in filters and metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolScopeKind {
    Model,
    Node,
    Relationship,
}

impl ToolScopeKind {
    pub const ALL: [Self; 3] = [Self::Model, Self::Node, Self::Relationship];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Node => "node",
            Self::Relationship => "relationship",
        }
    }

    fn expected_names() -> String {
        Self::ALL
            .map(|kind| format!("'{}'", kind.as_str()))
            .join(", ")
    }
}

impl fmt::Display for ToolScopeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed parse failure returned by [`ToolScopeKind::from_str`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid tool scope '{raw}': expected one of {}",
    ToolScopeKind::expected_names()
)]
pub struct ParseToolScopeError {
    pub raw: String,
}

impl FromStr for ToolScopeKind {
    type Err = ParseToolScopeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| ParseToolScopeError { raw: s.to_owned() })
    }
}

/// One resolved ontology tool in [`super::OntologyToolCatalog`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTool {
    pub name: String,
    pub id: String,
    pub scope: ToolScope,
    pub tool_type: ToolType,
    pub title: String,
    pub description: String,
    pub query: String,
    pub parameters: IndexMap<String, ToolParameter>,
    pub entity_aliases: Vec<String>,
}

impl ResolvedTool {
    pub fn is_read_only(&self) -> bool {
        self.tool_type == ToolType::CanonicalReadQuery
    }

    /// JSON Schema for the tool's parameters (`additionalProperties: false`,
    /// every declared parameter listed in `required`).
    pub fn input_schema(&self) -> Result<JsonValue, ToolArgError> {
        build_input_schema(&self.name, &self.parameters)
    }

    /// Validate JSON arguments strictly against declared parameter types and
    /// convert them to Cypher parameter values.
    pub fn validate_and_bind_args(
        &self,
        args: &JsonMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, CoreValue>, ToolArgError> {
        validate_and_bind_tool_args(&self.name, &self.parameters, args)
    }
}
