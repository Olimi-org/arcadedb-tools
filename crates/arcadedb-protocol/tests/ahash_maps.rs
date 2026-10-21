//! Integration tests for the `ahash` feature — aHash maps as first-class
//! wire maps: they bind as the wire `Map` (encode) and decode back into an
//! `AHashMap` (decode), with no std↔aHash conversion anywhere in between.
//!
//! Consume the crate exactly like external users (path dependency), so the
//! generated code resolves the default `::arcadedb_protocol` runtime path.

#![cfg(feature = "ahash")]

use ahash::AHashMap;
use serde::Deserialize;

use arcadedb_protocol::proto::com::arcadedb::grpc::{grpc_value::Kind, GrpcValue};
use arcadedb_protocol::record::{FromGrpcValue, ToGrpcRecord};
use arcadedb_protocol::{params, IntoGrpcValue, Params, RecordDecode, RecordEncode};

// ---------------------------------------------------------------------------
// Test DTOs
// ---------------------------------------------------------------------------

/// A DTO whose map column is an aHash map — the derive must treat it as a
/// wire map in both directions.
#[derive(Debug, Clone, PartialEq, Deserialize, RecordDecode, RecordEncode)]
struct AltRow {
    item_id: i64,
    labels: AHashMap<String, String>,
    scores: AHashMap<String, f64>,
}

/// A DTO with an aHash SET column — sets ride the wire list.
#[derive(Debug, Clone, PartialEq, Deserialize, RecordDecode, RecordEncode)]
struct AltSetRow {
    item_id: i64,
    tags: ahash::AHashSet<String>,
}

// ---------------------------------------------------------------------------
// Encode
// ---------------------------------------------------------------------------

#[test]
fn ahash_map_binds_as_the_wire_map() {
    let mut labels = AHashMap::new();
    labels.insert("genre".to_string(), "utility".to_string());
    labels.insert("tier".to_string(), "gold".to_string());

    let value = labels.into_value();
    let Some(Kind::MapValue(map)) = &value.kind else {
        panic!(
            "an aHash map must bind as the wire `Map`, got {:?}",
            value.kind
        );
    };
    assert_eq!(map.entries.len(), 2);
    assert_eq!(
        map.entries["genre"].kind,
        Some(Kind::StringValue("utility".into()))
    );
}

#[test]
fn ahash_map_is_a_valid_params_value() {
    let mut filter = AHashMap::new();
    filter.insert("genre".to_string(), "utility".to_string());

    let p = params! {
        title: "Red Widget",
        filter: filter,
    };

    assert!(p.contains_key("title"));
    let Some(Kind::MapValue(map)) = &p["filter"].kind else {
        panic!("the aHash map must reach the wire as a `Map`");
    };
    assert_eq!(
        map.entries["genre"].kind,
        Some(Kind::StringValue("utility".into()))
    );
}

#[test]
fn ahash_map_becomes_the_params_map() {
    let mut p = AHashMap::new();
    p.insert(
        "id".to_string(),
        GrpcValue {
            kind: Some(Kind::Int64Value(7)),
            logical_type: String::new(),
        },
    );

    let params = Params::from(p);
    assert_eq!(params["id"].kind, Some(Kind::Int64Value(7)));
}

#[test]
fn params_from_map_accepts_any_map() {
    let mut p = AHashMap::new();
    p.insert(
        "id".to_string(),
        GrpcValue {
            kind: Some(Kind::Int64Value(7)),
            logical_type: String::new(),
        },
    );

    let params = Params::from_map(p);
    assert_eq!(params["id"].kind, Some(Kind::Int64Value(7)));
}

#[test]
fn ahash_map_field_encodes_as_a_wire_map() {
    let mut labels = AHashMap::new();
    labels.insert("genre".to_string(), "utility".to_string());
    let row = AltRow {
        item_id: 42,
        labels,
        scores: AHashMap::new(),
    };

    let record = row.to_grpc_record("item");
    assert_eq!(record.r#type, "item");
    let Some(Kind::MapValue(map)) = &record.properties["labels"].kind else {
        panic!("the aHash map field must encode as the wire `Map`");
    };
    assert_eq!(
        map.entries["genre"].kind,
        Some(Kind::StringValue("utility".into()))
    );
}

#[test]
fn param_map_collects_into_an_ahash_map() {
    let row = AltRow {
        item_id: 42,
        labels: AHashMap::new(),
        scores: AHashMap::new(),
    };

    let map: AHashMap<String, GrpcValue> = row.to_param_map();
    assert_eq!(map.len(), 3);
    assert_eq!(map["item_id"].kind, Some(Kind::Int64Value(42)));
}

// ---------------------------------------------------------------------------
// Decode
// ---------------------------------------------------------------------------

#[test]
fn ahash_map_field_decodes_from_the_wire_map() {
    let mut labels = AHashMap::new();
    labels.insert("genre".to_string(), "utility".to_string());

    let value = GrpcValue {
        kind: Some(Kind::MapValue(arcadedb_protocol::GrpcMap {
            entries: labels
                .into_iter()
                .map(|(k, v)| {
                    (
                        k,
                        GrpcValue {
                            kind: Some(Kind::StringValue(v)),
                            logical_type: String::new(),
                        },
                    )
                })
                .collect(),
        })),
        logical_type: String::new(),
    };

    let decoded: AHashMap<String, String> = AHashMap::from_grpc_value(&value).expect("decodes");
    assert_eq!(decoded.get("genre").map(String::as_str), Some("utility"));
}

#[test]
fn ahash_map_field_round_trips_through_the_derives() {
    let mut labels = AHashMap::new();
    labels.insert("genre".to_string(), "utility".to_string());
    let row = AltRow {
        item_id: 42,
        labels,
        scores: AHashMap::new(),
    };

    let record = row.to_grpc_record("item");
    let back = AltRow::try_from(&record).expect("decodes");

    assert_eq!(back.item_id, 42);
    assert_eq!(
        back.labels.get("genre").map(String::as_str),
        Some("utility")
    );
}

// ---------------------------------------------------------------------------
// Sets
// ---------------------------------------------------------------------------

#[test]
fn ahash_set_field_round_trips_through_the_derives() {
    let mut tags = ahash::AHashSet::new();
    tags.insert("red".to_string());
    tags.insert("blue".to_string());
    let row = AltSetRow { item_id: 7, tags };

    let record = row.to_grpc_record("item");
    let Some(Kind::ListValue(list)) = &record.properties["tags"].kind else {
        panic!("an aHash set must encode as the wire list");
    };
    assert_eq!(list.values.len(), 2);

    let back = AltSetRow::try_from(&record).expect("decodes");
    assert_eq!(back.item_id, 7);
    assert!(back.tags.contains("red"));
    assert!(back.tags.contains("blue"));
}

// ---------------------------------------------------------------------------
// Diff-based updates
// ---------------------------------------------------------------------------
#[test]
fn changed_param_map_collects_into_an_ahash_map() {
    let old = AltRow {
        item_id: 1,
        labels: AHashMap::new(),
        scores: AHashMap::new(),
    };
    let new = AltRow {
        item_id: 2,
        labels: AHashMap::new(),
        scores: AHashMap::new(),
    };

    let changed: AHashMap<String, GrpcValue> = arcadedb_protocol::changed_param_map(&old, &new);
    assert!(changed.contains_key("item_id"));
}
