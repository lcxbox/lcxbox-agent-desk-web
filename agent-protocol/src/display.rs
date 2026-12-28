//! Typed display data. Positions are stable across previews and snapshots.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    SchemaRead,
    SchemaWrite,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DisplayKind {
    Reset,
    Remove,
    Markdown,
    Line,
    Bar,
    Pie,
    Metrics,
    Processes,
    Compare,
    Button,
    Form,
    #[default]
    Unavailable,
}

#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
pub struct DisplayRow {
    pub label: String,
    pub values: Vec<Option<String>>,
}

#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
pub struct DisplayField {
    pub kind: String,
    pub label: String,
    pub required: bool,
    pub options: Vec<String>,
}

#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
pub struct DisplayPart {
    pub segment: u32,
    pub position: u32,
    pub kind: DisplayKind,
    pub text: String,
    pub unit: String,
    pub series: Vec<String>,
    pub rows: Vec<DisplayRow>,
    pub fields: Vec<DisplayField>,
    pub action: String,
    pub target: u32,
    pub device: String,
    pub device_ref: String,
    pub received_at: Option<u64>,
    pub sampled: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct DisplayDelta {
    pub is_start: bool,
    pub part: DisplayPart,
}
