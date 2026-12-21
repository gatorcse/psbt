//! Versioned CLI contracts for clients of the project-selected scpk executable.
use crate::{
    CommandError,
    deps::{CandidateReport, Inventory, OutdatedReport, TargetedPin, UpdateReport},
};
use schemars::{JsonSchema, Schema, generate::SchemaSettings, transform::RecursiveTransform};
use serde::Serialize;

/// Failure reported by a standalone command after argument parsing.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorResponse<'a> {
    #[schemars(extend("const" = false))]
    ok: bool,
    #[schemars(extend("const" = 1))]
    schema_version: u32,
    error: &'a CommandError,
}

impl<'a> ErrorResponse<'a> {
    pub fn new(error: &'a CommandError) -> Self {
        Self { ok: false, schema_version: 1, error }
    }
}

fn output<T: JsonSchema>() -> Schema {
    // Some lock types reject unknown fields when reading YAML. CLI readers
    // must accept new output fields, even inside those nested objects.
    let allow_additions = |schema: &mut Schema| {
        if schema.get("additionalProperties") == Some(&serde_json::Value::Bool(false)) {
            schema.remove("additionalProperties");
        }
    };
    SchemaSettings::draft2020_12()
        .for_serialize()
        .with_transform(RecursiveTransform(allow_additions))
        .into_generator()
        .into_root_schema_for::<T>()
}

/// Paths relative to schema/api. Versions advance independently by contract.
pub fn schemas() -> [(&'static str, Schema); 6] {
    // Batch v1 has no envelope. Its version lives in the path; the CLI
    // rejects empty batches before resolving any requests.
    let mut batch = schemars::schema_for!(Vec<TargetedPin>);
    batch.insert("minItems".into(), 1.into());
    [
        ("candidates/v1.json", output::<CandidateReport>()),
        ("deps/v1.json", output::<Inventory>()),
        ("error/v1.json", output::<ErrorResponse>()),
        ("outdated/v1.json", output::<OutdatedReport>()),
        ("update/v1.json", output::<UpdateReport>()),
        ("update-batch/v1.json", batch),
    ]
}
