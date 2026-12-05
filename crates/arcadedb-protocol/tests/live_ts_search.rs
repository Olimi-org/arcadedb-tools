//! Live-server suites for the time-series RPCs, the search trio, and the
//! temporal column types. Run like `tests/live_server.rs`: the `integration`
//! feature and the `ARCADEDB_*` env vars.

#![cfg(feature = "integration")]

use std::collections::HashMap;

use arcadedb_protocol::proto::com::arcadedb::grpc::grpc_value::Kind;
use arcadedb_protocol::temporal::IsoDuration;
use arcadedb_protocol::{
    testutil::TestDatabase, ArcadeDbClient, ClientOptions, IntoGrpcValue, OffsetTime, RecordDecode,
    RecordEncode,
};

async fn db() -> TestDatabase {
    let options = ClientOptions::from_env().expect("ARCADEDB_* env vars");
    TestDatabase::spawn(options, "livets")
        .await
        .expect("spawn test database")
}

// ---------------------------------------------------------------------------
// Time series
// ---------------------------------------------------------------------------

const TS_TYPE_SQL: &str =
    "CREATE TIMESERIES TYPE reading TIMESTAMP ts TAGS (device STRING) FIELDS (temp DOUBLE)";

#[tokio::test]
async fn time_series_write_query_aggregate_latest() {
    let db = db().await;
    let client = db.client();
    client
        .execute(db.name(), TS_TYPE_SQL)
        .await
        .expect("create ts type");

    let summary = client
        .ts()
        .write(
            db.name(),
            "reading",
            vec![
                arcadedb_protocol::ts::Sample::at_ms(1_700_000_000_000)
                    .tag("device", "d1")
                    .field("temp", 20.5),
                arcadedb_protocol::ts::Sample::at_ms(1_700_000_060_000)
                    .tag("device", "d1")
                    .field("temp", 22.5),
                arcadedb_protocol::ts::Sample::at_ms(1_700_000_120_000)
                    .tag("device", "d2")
                    .field("temp", 24.5),
            ],
        )
        .await
        .expect("write");
    assert_eq!(summary.received, 3);
    assert_eq!(
        summary.written, 3,
        "undeclared: {:?}",
        summary.undeclared_keys
    );
    assert_eq!(summary.dropped, 0);

    // Raw rows: the projection carries the field column; the timestamp
    // column is always first.
    let result = client
        .ts()
        .query(db.name(), "reading")
        .fields(&["temp"])
        .run()
        .await
        .expect("query");
    assert!(!result.truncated);
    assert_eq!(result.rows.len(), 3);
    let temps: Vec<f64> = result
        .rows
        .iter()
        .map(|row| {
            row.get_as::<f64>("temp")
                .expect("decode")
                .expect("temp present")
        })
        .collect();
    assert_eq!(temps, vec![20.5, 22.5, 24.5]);

    // Aggregated buckets.
    let agg = client
        .ts()
        .query(db.name(), "reading")
        .tag("device", "d1")
        .aggregate(
            60_000,
            [arcadedb_protocol::ts::TsAggRequest::avg("temp").alias("avg_temp")],
        )
        .run()
        .await
        .expect("aggregate");
    assert_eq!(agg.buckets.len(), 2, "d1 wrote two one-minute buckets");
    let avg: f64 = agg.buckets[0]
        .values
        .get("avg_temp")
        .and_then(|v| match &v.kind {
            Some(Kind::DoubleValue(d)) => Some(*d),
            _ => None,
        })
        .expect("avg_temp value");
    assert!((avg - 20.5).abs() < 1e-9);

    // Point lookup.
    let latest = client
        .ts()
        .latest(db.name(), "reading", &[("device", "d1".into_value())])
        .await
        .expect("latest")
        .expect("a sample exists for d1");
    assert_eq!(
        latest.get_as::<f64>("temp").expect("decode").expect("temp"),
        22.5
    );

    // A tag selection with no samples is `None`, not an error.
    let none = client
        .ts()
        .latest(db.name(), "reading", &[("device", "missing".into_value())])
        .await
        .expect("latest");
    assert!(none.is_none());
}

#[tokio::test]
async fn time_series_limit_reports_truncation() {
    let db = db().await;
    let client = db.client();
    client
        .execute(db.name(), TS_TYPE_SQL)
        .await
        .expect("create ts type");
    client
        .ts()
        .write(
            db.name(),
            "reading",
            (0..3).map(|i| {
                arcadedb_protocol::ts::Sample::at_ms(1_700_000_000_000 + i * 60_000)
                    .tag("device", "d1")
                    .field("temp", 20.0 + i as f64)
            }),
        )
        .await
        .expect("write");

    let result = client
        .ts()
        .query(db.name(), "reading")
        .limit(2)
        .run()
        .await
        .expect("query");
    assert_eq!(result.rows.len(), 2);
    assert!(result.truncated, "the limit cut the series short");
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_text_search_returns_typed_hits() {
    let db = db().await;
    let client = db.client();
    client
        .execute(db.name(), "CREATE DOCUMENT TYPE doc IF NOT EXISTS")
        .await
        .expect("create type");
    client
        .execute(db.name(), "CREATE PROPERTY doc.title IF NOT EXISTS STRING")
        .await
        .expect("create type");
    client
        .execute(
            db.name(),
            "CREATE INDEX doc_title_fulltext IF NOT EXISTS ON doc (title) FULL_TEXT",
        )
        .await
        .expect("create full-text index");
    client
        .execute(db.name(), "INSERT INTO doc SET title = 'ArcadeDB features'")
        .await
        .expect("insert");

    let resp = client
        .search()
        .full_text(db.name(), "doc_title_fulltext", "ArcadeDB", 10)
        .await
        .expect("search");
    assert!(resp.count >= 1);
    let titles: Vec<String> = resp
        .hits()
        .iter()
        .map(|hit| hit.decode::<SearchDoc>().expect("typed decode").title)
        .collect();
    assert!(titles.iter().any(|t| t.contains("ArcadeDB")));
}

#[tokio::test]
async fn vector_search_finds_the_nearest_row() {
    let db = db().await;
    let client = db.client();
    client
        .execute(db.name(), "CREATE DOCUMENT TYPE doc IF NOT EXISTS")
        .await
        .expect("create type");
    client
        .execute(db.name(), "CREATE PROPERTY doc.title IF NOT EXISTS STRING")
        .await
        .expect("declare title");
    client
        .execute(
            db.name(),
            "CREATE PROPERTY doc.embedding IF NOT EXISTS ARRAY_OF_FLOATS",
        )
        .await
        .expect("create type");
    client
        .execute(
            db.name(),
            "CREATE INDEX doc_embedding_vec IF NOT EXISTS ON doc (embedding) LSM_VECTOR \
             METADATA {\"dimensions\": 3, \"similarity\": \"COSINE\"}",
        )
        .await
        .expect("create vector index");
    client
        .execute(
            db.name(),
            "INSERT INTO doc SET title = 'near', embedding = [0.1, 0.2, 0.3]",
        )
        .await
        .expect("insert near");
    client
        .execute(
            db.name(),
            "INSERT INTO doc SET title = 'far', embedding = [-0.9, -0.9, -0.9]",
        )
        .await
        .expect("insert far");

    let resp = client
        .search()
        .vector(db.name(), "doc_embedding_vec", &[0.1, 0.2, 0.3], 2)
        .await
        .expect("vector search");
    assert!(resp.count >= 1);
    let nearest = resp.hits().first().expect("hits");
    assert_eq!(nearest.decode::<SearchDoc>().expect("decode").title, "near");
}

#[tokio::test]
async fn hybrid_search_fuses_both_legs() {
    let db = db().await;
    let client = db.client();
    client
        .execute(db.name(), "CREATE DOCUMENT TYPE doc IF NOT EXISTS")
        .await
        .expect("create type");
    client
        .execute(db.name(), "CREATE PROPERTY doc.title IF NOT EXISTS STRING")
        .await
        .expect("declare title");
    client
        .execute(
            db.name(),
            "CREATE PROPERTY doc.embedding IF NOT EXISTS ARRAY_OF_FLOATS",
        )
        .await
        .expect("create type");
    client
        .execute(
            db.name(),
            "CREATE INDEX doc_title_fulltext IF NOT EXISTS ON doc (title) FULL_TEXT",
        )
        .await
        .expect("full-text index");
    client
        .execute(
            db.name(),
            "CREATE INDEX doc_embedding_vec IF NOT EXISTS ON doc (embedding) LSM_VECTOR \
             METADATA {\"dimensions\": 3, \"similarity\": \"COSINE\"}",
        )
        .await
        .expect("vector index");
    client
        .execute(
            db.name(),
            "INSERT INTO doc SET title = 'ArcadeDB features', embedding = [0.1, 0.2, 0.3]",
        )
        .await
        .expect("insert");

    let resp = client
        .search()
        .hybrid(db.name(), "doc_embedding_vec", &[0.1, 0.2, 0.3], 5)
        .await
        .expect("hybrid search");
    assert!(resp.count >= 1);
}

#[derive(Debug, PartialEq, RecordDecode, RecordEncode)]
struct SearchDoc {
    title: String,
}

// ---------------------------------------------------------------------------
// Temporal column types (26.10.2)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, RecordDecode, RecordEncode)]
struct TemporalRow {
    zdt: chrono::DateTime<chrono::FixedOffset>,
    otime: OffsetTime,
    ltime: chrono::NaiveTime,
    dur: IsoDuration,
}

#[tokio::test]
async fn temporal_columns_round_trip_typed() {
    let db = db().await;
    let client = db.client();
    client
        .execute(db.name(), "CREATE DOCUMENT TYPE temporal_row IF NOT EXISTS")
        .await
        .expect("create type");
    for (name, kind) in [
        ("zdt", "ZONED_DATETIME"),
        ("otime", "OFFSET_TIME"),
        ("ltime", "LOCAL_TIME"),
        ("dur", "DURATION"),
    ] {
        client
            .execute(
                db.name(),
                &format!("CREATE PROPERTY temporal_row.{name} IF NOT EXISTS {kind}"),
            )
            .await
            .expect("declare temporal property");
    }
    client
        .execute(db.name(), "CREATE DOCUMENT TYPE doc IF NOT EXISTS")
        .await
        .expect("create type");

    let zdt = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:30:00+01:00").unwrap();
    let otime = OffsetTime::new(
        chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        chrono::FixedOffset::east_opt(-5 * 3600).unwrap(),
    );
    let ltime = chrono::NaiveTime::from_hms_opt(10, 15, 30).unwrap();
    let dur = IsoDuration::new(1, 2, 3, 0);

    client
        .create_record(
            db.name(),
            "temporal_row",
            vec![
                ("zdt", zdt.into_value()),
                ("otime", otime.into_value()),
                ("ltime", ltime.into_value()),
                ("dur", dur.into_value()),
            ],
        )
        .await
        .expect("insert temporal row");

    let back: TemporalRow = client
        .fetch_optional(
            db.name(),
            "SELECT FROM temporal_row LIMIT 1",
            HashMap::new(),
        )
        .await
        .expect("query")
        .expect("row");
    assert_eq!(
        back,
        TemporalRow {
            zdt,
            otime,
            ltime,
            dur
        }
    );
}
