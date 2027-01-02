//! Shared parts of the project file's JSON Schema (#1853 piece 2), for the crates whose saved
//! types it is generated from.

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};

/// A part of the project file the schema doesn't describe yet: any JSON object (described in
/// later pull requests of #1853 piece 2, crate by crate).
pub struct Open;

impl JsonSchema for Open {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Open".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "description": "Any object: this schema doesn't describe its fields."
        })
    }
}

/// A value read leniently: whatever the field holds opens, a value this RustGIS can't read being
/// taken as none. Any JSON value.
pub struct Lenient;

impl JsonSchema for Lenient {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Lenient".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Read leniently: any value opens, one this RustGIS can't read being taken as none."
        })
    }
}
