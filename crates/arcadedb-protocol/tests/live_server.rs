//! Live-server suites. Run with the `integration` feature against a live
//! ArcadeDB server; connection settings come from the `ARCADEDB_*` env vars
//! (`ClientOptions::from_env`). Each test gets its own database via
//! [`testutil::TestDatabase`], so cleanup is automatic.

#![cfg(feature = "integration")]

use std::collections::HashMap;
use std::ops::ControlFlow;

use arcadedb_protocol::proto::com::arcadedb::grpc::TransactionIsolation;
use arcadedb_protocol::record::ToGrpcRecord;
use arcadedb_protocol::{
    params, testutil::TestDatabase, ArcadeDbClient, ArcadeDbError, ClientOptions, GrpcRecord,
    IntoGrpcValue, Link, RecordDecode, RecordEncode,
};

/// One database per test: unique name, dropped on Drop.
async fn db() -> TestDatabase {
    let options = ClientOptions::from_env().expect("ARCADEDB_* env vars");
    TestDatabase::spawn(options, "live")
        .await
        .expect("spawn test database")
}

async fn create_article_type(client: &ArcadeDbClient, name: &str) {
    client
        .execute(name, "CREATE DOCUMENT TYPE article IF NOT EXISTS")
        .await
        .expect("create type");
}

#[derive(Debug, PartialEq, RecordDecode, RecordEncode)]
struct Article {
    title: String,
    year: i64,
}

fn article_records(rows: &[Article]) -> Vec<GrpcRecord> {
    rows.iter().map(|a| a.to_grpc_record("article")).collect()
}

#[tokio::test]
async fn typed_query_round_trip() {
    let db = db().await;
    let client = db.client();
    create_article_type(client, db.name()).await;

    client
        .create_record(
            db.name(),
            "article",
            vec![
                ("title", "ArcadeDB features".into_value()),
                ("year", 2026i64.into_value()),
            ],
        )
        .await
        .expect("insert");

    let found: Article = client
        .fetch_optional(
            db.name(),
            "SELECT FROM article WHERE title = :title LIMIT 1",
            params! { title: "ArcadeDB features" },
        )
        .await
        .expect("query")
        .expect("row exists");
    assert_eq!(
        found,
        Article {
            title: "ArcadeDB features".into(),
            year: 2026
        }
    );
}

#[tokio::test]
async fn stream_query_reports_batches() {
    let db = db().await;
    let client = db.client();
    create_article_type(client, db.name()).await;

    let rows: Vec<Article> = (0..50)
        .map(|i| Article {
            title: format!("row {i}"),
            year: 2000 + i,
        })
        .collect();
    client
        .bulk_insert(db.name(), "article", &["title"], article_records(&rows))
        .await
        .expect("bulk insert");

    let summary = client
        .stream_query(db.name(), "SELECT FROM article", |batch| {
            assert!(!batch.records.is_empty());
            ControlFlow::Continue(())
        })
        .await
        .expect("stream");
    assert_eq!(summary.rows, 50);
    assert!(summary.batches >= 1);
}

#[tokio::test]
async fn transaction_commit_and_rollback() {
    let db = db().await;
    let client = db.client();
    create_article_type(client, db.name()).await;

    // Commit path: the write inside the tx becomes visible after commit.
    let tx = client
        .transaction(db.name(), TransactionIsolation::ReadCommitted)
        .await
        .expect("begin");
    assert!(
        matches!(
            tx.effective_isolation(),
            Some(TransactionIsolation::ReadCommitted)
        ),
        "26.11 servers report the effective isolation"
    );
    tx.execute(
        "sql",
        "INSERT INTO article SET title = 'committed', year = 1",
    )
    .await
    .expect("insert in tx");
    tx.commit().await.expect("commit");
    let rows: Vec<Article> = client
        .query(db.name(), "SELECT FROM article WHERE title = 'committed'")
        .await
        .expect("query after commit")
        .rows_all()
        .expect("decode");
    assert_eq!(rows.len(), 1);

    // Rollback path: the write stays invisible.
    let tx = client
        .transaction(db.name(), TransactionIsolation::RepeatableRead)
        .await
        .expect("begin");
    tx.execute(
        "sql",
        "INSERT INTO article SET title = 'rolled back', year = 2",
    )
    .await
    .expect("insert in tx");
    tx.rollback().await.expect("rollback");
    let rows: Vec<Article> = client
        .query(db.name(), "SELECT FROM article WHERE title = 'rolled back'")
        .await
        .expect("query after rollback")
        .rows_all()
        .expect("decode");
    assert!(rows.is_empty());
}

#[tokio::test]
async fn serializable_is_rejected_client_side() {
    let db = db().await;
    let err = db
        .client()
        .begin_transaction(db.name(), TransactionIsolation::Serializable)
        .await
        .expect_err("SERIALIZABLE must be refused before the wire");
    assert!(matches!(err, ArcadeDbError::InvalidInput { .. }));
}

#[tokio::test]
async fn record_lifecycle_and_bulk_upsert_summary() {
    let db = db().await;
    let client = db.client();
    create_article_type(client, db.name()).await;
    client
        .execute(
            db.name(),
            "CREATE PROPERTY article.title IF NOT EXISTS STRING",
        )
        .await
        .expect("declare title property");
    client
        .execute(
            db.name(),
            "CREATE INDEX article_title_key IF NOT EXISTS ON article (title) UNIQUE",
        )
        .await
        .expect("create index");

    let resp = client
        .create_record(
            db.name(),
            "article",
            vec![("title", "t0".into_value()), ("year", 0i64.into_value())],
        )
        .await
        .expect("create");
    let rid = Link::parse(&resp.rid).expect("rid");

    let updated = client
        .update_record_partial(db.name(), &rid, params! { year: 42i64 })
        .await
        .expect("update");
    assert!(updated);

    // Upsert over the existing t0 and a fresh t1: one update, one insert.
    let rows = vec![
        Article {
            title: "t0".into(),
            year: 7,
        },
        Article {
            title: "t1".into(),
            year: 8,
        },
    ];
    let summary = client
        .bulk_upsert(
            db.name(),
            "article",
            &["title"],
            &["year"],
            article_records(&rows),
        )
        .await
        .expect("bulk upsert");
    assert_eq!(summary.updated, 1);
    assert_eq!(summary.inserted, 1);

    assert!(client.delete_record(db.name(), &rid).await.expect("delete"));
    // CONFLICT_UPDATE rewrites the existing record in place — the upserted
    // t0 kept the original rid — so the delete removes it; t1 stays.
    let gone: Option<Article> = client
        .fetch_optional(
            db.name(),
            "SELECT FROM article WHERE title = 't0'",
            HashMap::new(),
        )
        .await
        .expect("query");
    assert!(gone.is_none());
    let kept: Article = client
        .fetch_optional(
            db.name(),
            "SELECT FROM article WHERE title = 't1'",
            HashMap::new(),
        )
        .await
        .expect("query")
        .expect("t1 survives");
    assert_eq!(kept.year, 8);
}

#[tokio::test]
async fn server_reports_its_release() {
    let db = db().await;
    let info = db
        .client()
        .admin()
        .get_server_info()
        .await
        .expect("server info");
    assert!(
        info.version.starts_with("26.11"),
        "expected a 26.11.x server, got {}",
        info.version
    );
}

#[tokio::test]
async fn min_server_version_check_passes_on_current_release() {
    let options = ClientOptions::from_env()
        .expect("ARCADEDB_* env vars")
        .min_server_version(arcadedb_protocol::MIN_SERVER_VERSION);
    let db = TestDatabase::spawn(options, "livefloor")
        .await
        .expect("spawn with version floor");
    assert!(db.name().starts_with("livefloor"));
}

#[tokio::test]
async fn unknown_database_fails_with_not_found_status() {
    let db = db().await;
    let err = db
        .client()
        .query("no_such_database_live", "SELECT 1")
        .await
        .expect_err("unknown database must fail");
    // 26.11 answers NOT_FOUND where older releases answered INTERNAL.
    assert_eq!(err.code(), Some(tonic::Code::NotFound));
}

#[tokio::test]
async fn duplicate_create_database_normalizes_to_already_exists() {
    let db = db().await;
    let client = db.client();
    // The test database itself exists; creating it again must surface the
    // typed variant.
    let err = client
        .admin()
        .create_database(db.name(), "graph")
        .await
        .expect_err("duplicate create must fail");
    assert!(matches!(err, ArcadeDbError::AlreadyExists { .. }));
}

#[tokio::test]
async fn lookup_many_fetches_every_rid_in_one_round_trip() {
    let db = db().await;
    let client = db.client();
    create_article_type(client, db.name()).await;

    // Insert three articles, keeping each one's rid.
    let mut rids = Vec::new();
    for i in 0..3i64 {
        let resp = client
            .create_record(
                db.name(),
                "article",
                vec![
                    ("title", format!("m{i}").into_value()),
                    ("year", i.into_value()),
                ],
            )
            .await
            .expect("create");
        rids.push(Link::parse(&resp.rid).expect("rid"));
    }

    // One call decodes all three. Result-set order is not request order, so
    // match by title.
    let got: Vec<Article> = client
        .lookup_many(db.name(), &rids)
        .await
        .expect("lookup_many");
    assert_eq!(got.len(), 3);
    let mut titles: Vec<&str> = got.iter().map(|a| a.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(titles, ["m0", "m1", "m2"]);

    // An empty request short-circuits to an empty vec (no RPC).
    let none: Vec<Article> = client
        .lookup_many(db.name(), &[])
        .await
        .expect("empty lookup_many");
    assert!(none.is_empty());
}
