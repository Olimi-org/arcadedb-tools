//! The client-facing error type: every fallible [`ArcadeDbClient`](crate::ArcadeDbClient)
//! / [`DatabaseClient`](crate::DatabaseClient) call returns
//! [`Result<T, ArcadeDbError>`](Result) instead of an opaque error.
//! Matching on the failure category distinguishes transport vs.
//! server-rejected vs. decode vs. client-side validation errors, and the
//! gRPC [`tonic::Code`] stays inspectable.

use crate::record::RecordDecodeError;

/// The error type for all client operations.
///
/// Variants are grouped by failure category; see each variant.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ArcadeDbError {
    /// The connect retry loop exhausted its attempts (cold server that never
    /// came up, wrong address, …). `source` is the last transport error when
    /// at least one attempt got that far.
    #[error("failed to connect to ArcadeDB gRPC at {addr} after {attempts} attempts")]
    Connect {
        /// The `host:port` that was retried.
        addr: String,
        /// How many connect attempts were made.
        attempts: u32,
        /// The last underlying transport error, if any attempt produced one.
        #[source]
        source: Option<tonic::transport::Error>,
    },

    /// The endpoint string could not be parsed into a gRPC endpoint.
    #[error("invalid gRPC endpoint {addr}")]
    InvalidEndpoint {
        /// The rejected endpoint string.
        addr: String,
        /// Why the URI parser rejected it.
        #[source]
        source: http::uri::InvalidUri,
    },

    /// A gRPC call failed at the transport/status layer. The full
    /// [`tonic::Status`] is preserved — use [`ArcadeDbError::code`] to branch
    /// on the gRPC code (e.g. retry on `Unavailable`, fail fast on
    /// `Unauthenticated`).
    #[error("{operation} failed: {status} (in: {detail})")]
    Rpc {
        /// What the client was doing, e.g. `"query"`, `"commit transaction"`.
        operation: String,
        /// The operation's subject — the SQL text, rid, database name, … —
        /// empty when the operation has no natural subject.
        detail: String,
        /// The underlying gRPC status (code, message, metadata).
        #[source]
        status: tonic::Status,
    },

    /// The server rejected the operation because the target already exists
    /// (database, type, property, index). Normalized from both transport
    /// failures and `success = false` responses — the engine reports this
    /// only through the error *message* (no structured gRPC code yet), so the
    /// client detects it once at its boundary; matching this variant is the
    /// stable consumer-facing contract.
    #[error("{what}: {message}")]
    AlreadyExists {
        /// What the client was doing, e.g. `"create database"`.
        what: String,
        /// The server's own explanation.
        message: String,
    },

    /// The server processed the request but answered `success = false`.
    #[error("command failed: {message}")]
    CommandFailed {
        /// What the client was doing, e.g. `"commit transaction"`.
        operation: String,
        /// The server's own explanation.
        message: String,
        /// Records the server reported as affected, when it reports a count.
        affected: Option<i64>,
    },

    /// A typed decode of a returned record failed (e.g. the `TryFrom<&GrpcRecord>`
    /// in [`lookup`](crate::ArcadeDbClient::lookup)).
    #[error("decode {what}")]
    Decode {
        /// What was being decoded, e.g. `"lookup record #12:0"`.
        what: String,
        /// The typed decode failure — missing field, type mismatch, ….
        #[source]
        source: RecordDecodeError,
    },

    /// A read that was expected to return at least one row returned none
    /// ([`fetch_one`](crate::ArcadeDbClient::fetch_one),
    /// [`QueryResult::one`](crate::QueryResult::one),
    /// [`upsert_returning`](crate::ArcadeDbClient::upsert_returning)).
    /// Distinct from `Rpc` — the transport and the command both succeeded;
    /// the empty result *is* the answer.
    #[error("no rows returned by {operation} (expected at least one: {detail})")]
    NotFound {
        /// What was reading, e.g. `"fetch_one"`.
        operation: String,
        /// The query or subject that came up empty.
        detail: String,
    },

    /// Client-side validation rejected the call before it hit the wire
    /// (e.g. a `bulk_upsert_dtos` DTO without `#[record(key)]` columns).
    #[error("{message}")]
    InvalidInput {
        /// What was rejected and why.
        message: String,
    },

    /// The connected server is older than the requested minimum release
    /// ([`ClientOptions::min_server_version`](crate::ClientOptions::min_server_version)).
    /// The year+month line is the floor; patch releases of the same line pass.
    #[error("server version {server} is older than the required minimum {min}")]
    ServerTooOld {
        /// The version string the server reported (`GetServerInfo`).
        server: String,
        /// The requested floor.
        min: String,
    },

    /// The server answered `UNAVAILABLE`: the database cannot serve right
    /// now (closed, held by a restore, being dropped). The
    /// `arcadedb-exception-class` trailer on the source status names the
    /// cause; retry only after it clears.
    #[error("{operation} unavailable: {status} (in: {detail})")]
    Unavailable {
        /// What the client was doing.
        operation: String,
        /// The operation's subject.
        detail: String,
        /// The underlying gRPC status (code, message, metadata).
        #[source]
        status: tonic::Status,
    },

    /// The server answered `ABORTED`: the query admission gate refused the
    /// request (`arcadedb.queryMaxConcurrent`, queue timeout). Retryable.
    #[error("{operation} refused, server busy: {status} (in: {detail})")]
    Busy {
        /// What the client was doing.
        operation: String,
        /// The operation's subject.
        detail: String,
        /// The underlying gRPC status (code, message, metadata).
        #[source]
        status: tonic::Status,
    },

    /// The server answered `CANCELLED`: server-side work was terminated
    /// (`terminate query`, the client dropped the call, its deadline expired
    /// mid-call). Not retryable; transaction writes of the call are rolled
    /// back server-side.
    #[error("{operation} terminated server-side: {status} (in: {detail})")]
    Cancelled {
        /// What the client was doing.
        operation: String,
        /// The operation's subject.
        detail: String,
        /// The underlying gRPC status (code, message, metadata).
        #[source]
        status: tonic::Status,
    },

    /// A write whose answer was lost: the connection failed with a bare
    /// `UNAVAILABLE` (no `arcadedb-exception-class` trailer) or the request
    /// deadline expired after the send. The server may have applied the
    /// write — reconcile (read back, re-check) instead of retrying.
    #[error("{operation} may have been applied; the connection failed before an answer: {status} (in: {detail})")]
    WriteOutcomeUnknown {
        /// What the client was doing.
        operation: String,
        /// The operation's subject.
        detail: String,
        /// The underlying gRPC status (code, message, metadata).
        #[source]
        status: tonic::Status,
    },
}

impl ArcadeDbError {
    /// The gRPC status code, when this error carries a [`tonic::Status`]
    /// (the transport-level variants do: [`Rpc`](ArcadeDbError::Rpc),
    /// [`Unavailable`](ArcadeDbError::Unavailable),
    /// [`Busy`](ArcadeDbError::Busy),
    /// [`Cancelled`](ArcadeDbError::Cancelled),
    /// [`WriteOutcomeUnknown`](ArcadeDbError::WriteOutcomeUnknown)). Useful
    /// for retry/fail-fast branching without matching the variant structure.
    pub fn code(&self) -> Option<tonic::Code> {
        match self {
            ArcadeDbError::Rpc { status, .. }
            | ArcadeDbError::Unavailable { status, .. }
            | ArcadeDbError::Busy { status, .. }
            | ArcadeDbError::Cancelled { status, .. }
            | ArcadeDbError::WriteOutcomeUnknown { status, .. } => Some(status.code()),
            _ => None,
        }
    }

    /// The server's own error message, when there is one
    /// ([`ArcadeDbError::Rpc`], [`ArcadeDbError::CommandFailed`],
    /// [`ArcadeDbError::AlreadyExists`], and the transport-level variants
    /// carry it).
    pub fn server_message(&self) -> Option<&str> {
        match self {
            ArcadeDbError::Rpc { status, .. }
            | ArcadeDbError::Unavailable { status, .. }
            | ArcadeDbError::Busy { status, .. }
            | ArcadeDbError::Cancelled { status, .. }
            | ArcadeDbError::WriteOutcomeUnknown { status, .. } => Some(status.message()),
            ArcadeDbError::CommandFailed { message, .. } => Some(message),
            ArcadeDbError::AlreadyExists { message, .. } => Some(message),
            _ => None,
        }
    }
}

impl From<RecordDecodeError> for ArcadeDbError {
    /// Lift a record-decode failure into the crate error.
    ///
    /// The [`QueryResult`](crate::QueryResult) decoders
    /// ([`first`](crate::QueryResult::first), [`rows`](crate::QueryResult::rows),
    /// [`rows_all`](crate::QueryResult::rows_all)) yield `RecordDecodeError`
    /// directly, while the client `fetch_*` / `one` helpers already wrap decode
    /// in [`ArcadeDbError::Decode`]. This conversion lets both compose under a
    /// plain `?` without a hand-written map at every call site.
    fn from(source: RecordDecodeError) -> Self {
        ArcadeDbError::Decode {
            what: "record".into(),
            source,
        }
    }
}

/// The crate-wide result alias: every fallible client operation returns it.
pub type Result<T, E = ArcadeDbError> = std::result::Result<T, E>;
