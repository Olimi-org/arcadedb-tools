//! Time series — the 26.10.1 `TimeSeries*` RPCs: append
//! ([`TimeSeries::write`], [`TimeSeries::write_stream`]), read
//! ([`TimeSeries::query`], with aggregation buckets) and point lookup
//! ([`TimeSeries::latest`]).
//!
//! Two engine semantics worth knowing before writing anything:
//!
//! - **Appends are not transactional.** Samples commit as they are
//!   appended; `ROLLBACK` does not remove them, and a multi-point write
//!   refused at one row keeps everything before it.
//! - **Dropped samples are reported, not retried.** A tag or field key the
//!   type does not declare in that role, or a value a column cannot store,
//!   drops the point — the write still succeeds, and the summary's
//!   `undeclared_keys` / `unreadable_values` (capped at 100 entries) and
//!   `dropped` count are the only signal.

use std::collections::HashMap;
use std::future::Future;

use tokio_stream::{Stream, StreamExt};

use crate::client::{map_rpc_error, ArcadeDbClient};
use crate::encode::IntoGrpcValue;
use crate::error::{ArcadeDbError, Result};
use crate::proto::com::arcadedb::grpc::{
    TimeSeriesAggregation, TimeSeriesAggregationRequest, TimeSeriesAggregationType,
    TimeSeriesLatestRequest, TimeSeriesPoint, TimeSeriesPrecision, TimeSeriesQueryRequest,
    TimeSeriesRow, TimeSeriesTagFilter, TimeSeriesWriteChunk, TimeSeriesWriteRequest,
};
use crate::record::{FromGrpcValue, RecordDecodeError};

/// One measurement sample. Timestamps are milliseconds since the epoch
/// (`PRECISION MILLISECOND` is the only accepted type precision).
#[derive(Clone, Debug, Default)]
pub struct Sample {
    point: TimeSeriesPoint,
}

impl Sample {
    /// A sample at `timestamp` (epoch milliseconds).
    pub fn at_ms(timestamp: i64) -> Self {
        Self {
            point: TimeSeriesPoint {
                timestamp,
                ..Default::default()
            },
        }
    }

    /// Name a different measurement for this point (overrides the
    /// request-level default — how one write spans several types).
    pub fn measurement(mut self, name: &str) -> Self {
        self.point.r#type = name.into();
        self
    }

    /// A tag value (low-cardinality indexed dimension).
    pub fn tag(mut self, key: &str, value: impl IntoGrpcValue) -> Self {
        self.point.tags.insert(key.to_string(), value.into_value());
        self
    }

    /// A field value (high-cardinality measurement value).
    pub fn field(mut self, key: &str, value: impl IntoGrpcValue) -> Self {
        self.point
            .fields
            .insert(key.to_string(), value.into_value());
        self
    }
}

/// One aggregation over a field inside a bucket interval
/// ([`TsQuery::aggregate`]). Without an explicit alias the server names the
/// output column `<field>_<op>` lowercased, matching the HTTP endpoint.
#[derive(Clone, Debug)]
pub struct TsAggRequest {
    op: TimeSeriesAggregationType,
    field: String,
    alias: String,
}

impl TsAggRequest {
    fn new(op: TimeSeriesAggregationType, field: impl Into<String>) -> Self {
        Self {
            op,
            field: field.into(),
            alias: String::new(),
        }
    }

    /// Output column name (default `<field>_<op>` lowercased).
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = alias.into();
        self
    }

    pub fn sum(field: impl Into<String>) -> Self {
        Self::new(TimeSeriesAggregationType::TsAggSum, field)
    }
    pub fn avg(field: impl Into<String>) -> Self {
        Self::new(TimeSeriesAggregationType::TsAggAvg, field)
    }
    pub fn min(field: impl Into<String>) -> Self {
        Self::new(TimeSeriesAggregationType::TsAggMin, field)
    }
    pub fn max(field: impl Into<String>) -> Self {
        Self::new(TimeSeriesAggregationType::TsAggMax, field)
    }
    pub fn count(field: impl Into<String>) -> Self {
        Self::new(TimeSeriesAggregationType::TsAggCount, field)
    }
}

/// The time-series facade (`client.ts()`).
#[derive(Clone)]
pub struct TimeSeries {
    client: ArcadeDbClient,
}

impl ArcadeDbClient {
    /// The time-series facade — append, query and point-lookup RPCs.
    pub fn ts(&self) -> TimeSeries {
        TimeSeries {
            client: self.clone(),
        }
    }
}

impl TimeSeries {
    /// Append samples (milliseconds precision). Returns the server's
    /// summary — check `dropped` / `undeclared_keys` / `unreadable_values`
    /// rather than assuming every sample landed (see the module docs).
    pub async fn write(
        &self,
        database: &str,
        measurement: &str,
        points: impl IntoIterator<Item = Sample>,
    ) -> Result<crate::proto::com::arcadedb::grpc::TimeSeriesWriteSummary> {
        self.write_with_precision(
            database,
            measurement,
            TimeSeriesPrecision::TsPrecisionMilliseconds,
            points,
        )
        .await
    }

    /// [`write`](Self::write) with an explicit timestamp precision.
    pub async fn write_with_precision(
        &self,
        database: &str,
        measurement: &str,
        precision: TimeSeriesPrecision,
        points: impl IntoIterator<Item = Sample>,
    ) -> Result<crate::proto::com::arcadedb::grpc::TimeSeriesWriteSummary> {
        let points = collect_points(points, measurement)?;
        let req = TimeSeriesWriteRequest {
            database: database.into(),
            credentials: Some(self.client.creds()),
            r#type: measurement.into(),
            precision: precision as i32,
            points,
        };
        Ok(self
            .client
            .data_stub()
            .time_series_write(self.client.add_auth_headers(tonic::Request::new(req)))
            .await
            .map_err(|e| map_write(database, measurement, e))?
            .into_inner())
    }

    /// Append samples over a client stream: each item is one chunk of
    /// samples (the chunk carries `database` / `measurement` / `precision`;
    /// a point can still override the measurement). Back-pressure is the
    /// gRPC flow-control window — the server pulls one chunk at a time.
    /// Unlike [`write`](Self::write), the empty-tag check is server-side
    /// here: an offending chunk fails the whole call with
    /// `INVALID_ARGUMENT`.
    pub fn write_stream<'a, S>(
        &'a self,
        database: &'a str,
        measurement: &'a str,
        precision: TimeSeriesPrecision,
        chunks: S,
    ) -> impl Future<Output = Result<crate::proto::com::arcadedb::grpc::TimeSeriesWriteSummary>> + 'a
    where
        S: Stream<Item = Vec<Sample>> + Send + 'static,
    {
        let client = self.client.clone();
        let chunk_database = database.to_string();
        let chunk_measurement = measurement.to_string();
        let creds = self.client.creds();
        let stream = chunks.map(move |points| TimeSeriesWriteChunk {
            database: chunk_database.clone(),
            credentials: Some(creds.clone()),
            r#type: chunk_measurement.clone(),
            precision: precision as i32,
            points: points
                .into_iter()
                .map(|Sample { mut point }| {
                    if point.r#type.is_empty() {
                        point.r#type = chunk_measurement.clone();
                    }
                    point
                })
                .collect(),
        });

        async move {
            let req = tonic::Request::new(stream);
            Ok(client
                .data_stub()
                .time_series_write_stream(client.add_auth_headers(req))
                .await
                .map_err(|e| map_write(&database, &measurement, e))?
                .into_inner())
        }
    }

    /// Start a read: bounds, projection, tag filters, aggregation and the
    /// row limit all configure on the returned builder
    /// ([`TsQuery::run`] executes). Without aggregation the stream carries
    /// raw rows; with it, buckets.
    pub fn query(&self, database: &str, measurement: &str) -> TsQuery {
        TsQuery {
            client: self.client.clone(),
            database: database.into(),
            measurement: measurement.into(),
            from_timestamp: None,
            to_timestamp: None,
            fields: Vec::new(),
            tags: Vec::new(),
            limit: 0,
            batch_size: 0,
            aggregation: None,
            bucket_origin_ms: None,
            transaction_id: None,
        }
    }

    /// The most recent sample matching `tags` (`None` when the type — or
    /// the tag selection — holds no sample at all).
    pub async fn latest(
        &self,
        database: &str,
        measurement: &str,
        tags: &[(&str, crate::GrpcValue)],
    ) -> Result<Option<TsRow>> {
        let req = TimeSeriesLatestRequest {
            database: database.into(),
            credentials: Some(self.client.creds()),
            r#type: measurement.into(),
            tags: Some(tag_filter(tags)),
            transaction: None,
        };
        let resp = self
            .client
            .data_stub()
            .time_series_latest(self.client.add_auth_headers(tonic::Request::new(req)))
            .await
            .map_err(|e| map_write(database, measurement, e))?
            .into_inner();
        if !resp.found {
            return Ok(None);
        }
        Ok(resp.latest.map(|row| TsRow::from_parts(&resp.columns, row)))
    }
}

fn map_write(database: &str, measurement: &str, e: tonic::Status) -> ArcadeDbError {
    map_rpc_error("time-series write", &format!("{database}/{measurement}"), e)
}

fn tag_filter(tags: &[(&str, crate::GrpcValue)]) -> TimeSeriesTagFilter {
    TimeSeriesTagFilter {
        equals: tags
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    }
}

/// Validate + flatten samples into wire points. The server refuses
/// empty-string tag values with `INVALID_ARGUMENT`; a clear client-side
/// error names the offending key instead.
fn collect_points(
    samples: impl IntoIterator<Item = Sample>,
    default_measurement: &str,
) -> Result<Vec<TimeSeriesPoint>> {
    let mut points = Vec::new();
    for Sample { point } in samples {
        let mut point = point;
        if point.r#type.is_empty() {
            point.r#type = default_measurement.into();
        }
        for (key, value) in &point.tags {
            if key.is_empty()
                || matches!(&value.kind, Some(crate::proto::com::arcadedb::grpc::grpc_value::Kind::StringValue(s)) if s.is_empty())
            {
                return Err(ArcadeDbError::InvalidInput {
                    message: format!(
                        "time-series sample at {}: tag `{key}` must be non-empty (the server \
                         refuses empty tag values)",
                        point.timestamp
                    ),
                });
            }
        }
        points.push(point);
    }
    Ok(points)
}

/// The query builder — [`TimeSeries::query`] configures, [`TsQuery::run`]
/// drains the server stream into a [`TsQueryResult`].
#[derive(Clone)]
pub struct TsQuery {
    client: ArcadeDbClient,
    database: String,
    measurement: String,
    from_timestamp: Option<i64>,
    to_timestamp: Option<i64>,
    fields: Vec<String>,
    tags: Vec<(String, crate::GrpcValue)>,
    limit: i32,
    batch_size: i32,
    aggregation: Option<TimeSeriesAggregation>,
    bucket_origin_ms: Option<i64>,
    transaction_id: Option<String>,
}

impl TsQuery {
    /// Inclusive lower bound (epoch ms). Unset means unbounded — 0 is a
    /// real timestamp, not "no bound".
    pub fn from_ms(mut self, timestamp: i64) -> Self {
        self.from_timestamp = Some(timestamp);
        self
    }

    /// Inclusive upper bound (epoch ms).
    pub fn to_ms(mut self, timestamp: i64) -> Self {
        self.to_timestamp = Some(timestamp);
        self
    }

    /// Column projection; empty means every column. The timestamp column is
    /// always included and always first. A name matching no column of the
    /// type is refused before the first message.
    pub fn fields(mut self, fields: &[&str]) -> Self {
        self.fields = fields.iter().map(|s| (*s).to_string()).collect();
        self
    }

    /// Only rows whose tag equals `value`.
    pub fn tag(mut self, key: &str, value: impl IntoGrpcValue) -> Self {
        self.tags.push((key.to_string(), value.into_value()));
        self
    }

    /// Maximum rows (or buckets) across the whole stream; 0 = no
    /// client-side limit. The server's own ceiling
    /// (`server.grpcTimeSeriesMaxResultRows`, default 1000000) still applies
    /// and cannot be widened: a larger limit is refused with
    /// `RESOURCE_EXHAUSTED` before the first message. When the client limit
    /// cuts the answer short, [`TsQueryResult::truncated`] is true.
    pub fn limit(mut self, rows: i32) -> Self {
        self.limit = rows;
        self
    }

    /// Rows (or buckets) per streamed message; 0 lets the server choose.
    pub fn batch_size(mut self, rows: i32) -> Self {
        self.batch_size = rows;
        self
    }

    /// Aggregate into buckets of `bucket_interval_ms` milliseconds instead
    /// of returning raw rows.
    pub fn aggregate(
        mut self,
        bucket_interval_ms: i64,
        requests: impl IntoIterator<Item = TsAggRequest>,
    ) -> Self {
        self.aggregation = Some(TimeSeriesAggregation {
            bucket_interval_ms,
            requests: requests
                .into_iter()
                .map(|r| TimeSeriesAggregationRequest {
                    field: r.field,
                    r#type: r.op as i32,
                    alias: r.alias,
                })
                .collect(),
            bucket_origin_ms: self.bucket_origin_ms.unwrap_or(0),
        });
        self
    }

    /// Move the bucket grid (with a DST zone the server refuses).
    pub fn bucket_origin_ms(mut self, timestamp: i64) -> Self {
        self.bucket_origin_ms = Some(timestamp);
        if let Some(agg) = &mut self.aggregation {
            agg.bucket_origin_ms = timestamp;
        }
        self
    }

    /// Run the read inside this open transaction — it observes the
    /// transaction's uncommitted points; without it, only committed data.
    pub fn transaction(mut self, transaction_id: impl Into<String>) -> Self {
        self.transaction_id = Some(transaction_id.into());
        self
    }

    pub async fn run(self) -> Result<TsQueryResult> {
        let req = TimeSeriesQueryRequest {
            database: self.database.clone(),
            credentials: Some(self.client.creds()),
            r#type: self.measurement.clone(),
            from_timestamp: self.from_timestamp,
            to_timestamp: self.to_timestamp,
            fields: self.fields,
            tags: Some(TimeSeriesTagFilter {
                equals: self.tags.into_iter().collect(),
            }),
            limit: self.limit,
            batch_size: self.batch_size,
            aggregation: self.aggregation,
            transaction: self.transaction_id.map(|id| {
                crate::proto::com::arcadedb::grpc::TransactionContext {
                    transaction_id: id,
                    ..Default::default()
                }
            }),
        };

        let mut stream = self
            .client
            .data_stub()
            .time_series_query(self.client.add_auth_headers(tonic::Request::new(req)))
            .await
            .map_err(|e| map_rpc_error("time-series query", &self.database, e))?
            .into_inner();

        let mut measurement = String::new();
        let mut columns: Vec<String> = Vec::new();
        let mut aggregation_names: Vec<String> = Vec::new();
        let mut rows: Vec<TsRow> = Vec::new();
        let mut buckets: Vec<TsBucket> = Vec::new();
        let mut truncated = false;
        while let Some(message) = stream.next().await {
            let message = message
                .map_err(|e| map_rpc_error("time-series query stream", &self.database, e))?;
            measurement = message.r#type;
            if !message.columns.is_empty() {
                columns = message.columns;
            }
            if !message.aggregations.is_empty() {
                aggregation_names = message.aggregations;
            }
            rows.extend(
                message
                    .rows
                    .into_iter()
                    .map(|row| TsRow::from_parts(&columns, row)),
            );
            buckets.extend(
                message.buckets.into_iter().map(|b| TsBucket {
                    timestamp_ms: b.timestamp,
                    values: TsRow::from_parts(
                        &aggregation_names,
                        TimeSeriesRow { values: b.values },
                    )
                    .values,
                }),
            );
            if message.last {
                truncated = message.truncated;
            }
        }

        Ok(TsQueryResult {
            measurement,
            columns,
            rows,
            buckets,
            truncated,
        })
    }
}

/// A raw or bucketed row: the values are paired with the column (or
/// aggregation-alias) names of the answering stream.
#[derive(Clone, Debug, Default)]
pub struct TsRow {
    pub values: HashMap<String, crate::GrpcValue>,
}

impl TsRow {
    fn from_parts(columns: &[String], row: TimeSeriesRow) -> Self {
        Self {
            values: columns
                .iter()
                .cloned()
                .zip(row.values)
                .collect::<HashMap<_, _>>(),
        }
    }

    /// The timestamp column's value (epoch ms) — the timestamp column is
    /// always first in the answering stream's column list.
    pub fn timestamp_ms(&self, timestamp_column: &str) -> Option<i64> {
        self.get(timestamp_column).and_then(|v| match &v.kind {
            Some(crate::proto::com::arcadedb::grpc::grpc_value::Kind::Int64Value(n)) => Some(*n),
            _ => None,
        })
    }

    pub fn get(&self, column: &str) -> Option<&crate::GrpcValue> {
        self.values.get(column)
    }

    /// Typed decode of one column via [`FromGrpcValue`]
    /// (`row.get_as::<f64>("temp")`, or the temporal types for date/time
    /// columns).
    pub fn get_as<T>(&self, column: &str) -> std::result::Result<Option<T>, RecordDecodeError>
    where
        for<'de> T: FromGrpcValue<'de>,
    {
        self.get(column).map(T::from_grpc_value).transpose()
    }

    /// Decode the row into a `RecordDecode` DTO (property names = column
    /// names).
    pub fn decode<T>(&self, type_name: &str) -> std::result::Result<T, RecordDecodeError>
    where
        for<'r> T: TryFrom<&'r crate::GrpcRecord, Error = RecordDecodeError>,
    {
        let record = crate::GrpcRecord {
            rid: String::new(),
            r#type: type_name.to_string(),
            properties: self.values.clone(),
        };
        T::try_from(&record)
    }
}

/// A bucket from an aggregated read.
#[derive(Clone, Debug)]
pub struct TsBucket {
    /// Bucket start (epoch ms).
    pub timestamp_ms: i64,
    /// Aggregation outputs keyed by their alias.
    pub values: HashMap<String, crate::GrpcValue>,
}

/// The drained answer of [`TsQuery::run`]. `truncated` is only meaningful
/// together with a client-side `limit`: when true, the limit cut the answer
/// short and what was received is not the end of the data.
#[derive(Clone, Debug, Default)]
pub struct TsQueryResult {
    /// The measurement the server answered with.
    pub measurement: String,
    /// Raw rows: the column names, timestamp column first.
    pub columns: Vec<String>,
    /// Raw rows.
    pub rows: Vec<TsRow>,
    /// Aggregated buckets (empty for a raw read).
    pub buckets: Vec<TsBucket>,
    /// The client-side limit cut the answer short.
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_tag_values_are_refused_up_front() {
        let err = collect_points(
            vec![
                Sample::at_ms(1).tag("device", "d1"),
                Sample::at_ms(2).tag("device", ""),
            ],
            "sensor",
        )
        .unwrap_err();
        assert!(matches!(err, ArcadeDbError::InvalidInput { .. }));
        assert!(err.to_string().contains("`device`"));
    }

    #[test]
    fn samples_default_to_the_request_measurement() {
        let points = collect_points(
            vec![
                Sample::at_ms(1).field("temp", 21.5),
                Sample::at_ms(2).measurement("other").field("temp", 22.0),
            ],
            "sensor",
        )
        .unwrap();
        assert_eq!(points[0].r#type, "sensor");
        assert_eq!(points[1].r#type, "other");
    }
}
