//! Search — the 26.10.1 search RPCs: nearest-neighbor [`Search::vector`],
//! combined [`Search::hybrid`], and [`Search::full_text`]. Hits carry the
//! record, so a typed decode is one `decode::<T>()` away; every call accepts
//! an open transaction via `.transaction(id)` on the options.

use crate::proto::com::arcadedb::grpc::{
    FullTextSearchRequest, FullTextSearchResponse, HybridExpand, HybridSearchRequest,
    HybridSearchResponse, SearchHit, TransactionContext, VectorSearchRequest, VectorSearchResponse,
};
use crate::record::RecordDecodeError;
use crate::{client::ArcadeDbClient, error::Result};

/// How the hybrid legs are combined. `RRF` (the server default) is the only
/// strategy that can consume the graph expansion leg.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FusionStrategy {
    #[default]
    Rrf,
    Dbsf,
    Linear,
}

impl FusionStrategy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rrf => "RRF",
            Self::Dbsf => "DBSF",
            Self::Linear => "LINEAR",
        }
    }
}

/// The graph expansion leg's traversal direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    Out,
    In,
    Both,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Out => "out",
            Self::In => "in",
            Self::Both => "both",
        }
    }
}

/// Options for [`Search::vector_with_options`]. `k` is 1–1000 (default 10).
#[derive(Clone, Debug, Default)]
pub struct VectorOptions {
    pub index_name: String,
    pub query_vector: Vec<f32>,
    /// Sparse-vector indices instead of a dense `query_vector`.
    pub query_indices: Vec<i32>,
    pub k: i32,
    pub ef_search: Option<i32>,
    /// A read-only SQL WHERE predicate over the candidate window.
    pub filter: String,
    /// Search an `LSM_SPARSE_VECTOR` index.
    pub sparse: bool,
    /// Run the search inside this open transaction (read what it reads).
    pub transaction_id: Option<String>,
}

/// Options for [`Search::hybrid_with_options`]. The full-text leg needs
/// `fulltext_query` AND `fulltext_index_name` together; the expansion leg
/// only runs under `FusionStrategy::Rrf`.
#[derive(Clone, Debug, Default)]
pub struct HybridOptions {
    pub vector_index_name: String,
    pub query_vector: Vec<f32>,
    pub k: i32,
    pub ef_search: Option<i32>,
    pub sparse: bool,
    pub filter: String,
    pub fulltext_query: String,
    pub fulltext_index_name: String,
    pub fusion_strategy: FusionStrategy,
    /// Per-leg weights; the only accepted keys are `vector`, `fulltext`,
    /// `expand`, and a weight for a leg the request does not ask for is
    /// refused server-side.
    pub weights: Vec<(String, f32)>,
    pub expand: Option<HybridExpandOptions>,
    pub transaction_id: Option<String>,
}

/// The graph expansion leg, seeded from the union of the retrieval legs.
#[derive(Clone, Debug, Default)]
pub struct HybridExpandOptions {
    pub edge_types: Vec<String>,
    pub direction: Direction,
    pub max_depth: i32,
}

/// Options for [`Search::full_text_with_options`]: search a named index, or
/// a type's properties (index built on the fly per call).
#[derive(Clone, Debug, Default)]
pub struct FullTextOptions {
    pub query_text: String,
    pub index_name: String,
    pub type_name: String,
    pub properties: Vec<String>,
    pub limit: i32,
    pub transaction_id: Option<String>,
}

/// The search facade (`client.search()`).
#[derive(Clone)]
pub struct Search {
    client: ArcadeDbClient,
}

impl ArcadeDbClient {
    /// The search facade — vector, hybrid and full-text search RPCs.
    pub fn search(&self) -> Search {
        Search {
            client: self.clone(),
        }
    }
}

fn transaction_context(id: &Option<String>) -> Option<TransactionContext> {
    id.as_ref().map(|id| TransactionContext {
        transaction_id: id.clone(),
        ..Default::default()
    })
}

impl Search {
    /// Nearest-neighbor search over an `LSM_VECTOR` (or `LSM_SPARSE_VECTOR`
    /// with `sparse`) index. Convenience for [`Self::vector_with_options`].
    pub async fn vector(
        &self,
        database: &str,
        index_name: &str,
        query_vector: &[f32],
        k: u32,
    ) -> Result<VectorSearchResponse> {
        self.vector_with_options(
            database,
            VectorOptions {
                index_name: index_name.into(),
                query_vector: query_vector.to_vec(),
                k: k as i32,
                ..Default::default()
            },
        )
        .await
    }

    pub async fn vector_with_options(
        &self,
        database: &str,
        options: VectorOptions,
    ) -> Result<VectorSearchResponse> {
        let req = VectorSearchRequest {
            database: database.into(),
            credentials: Some(self.client.creds()),
            index_name: options.index_name,
            query_vector: options.query_vector,
            query_indices: options.query_indices,
            k: options.k,
            ef_search: options.ef_search,
            filter: options.filter,
            sparse: options.sparse,
            transaction: transaction_context(&options.transaction_id),
            ..Default::default()
        };
        Ok(self
            .client
            .data_stub()
            .vector_search(self.client.add_auth_headers(tonic::Request::new(req)))
            .await
            .map_err(|e| crate::client::map_rpc_error("vector search", database, e))?
            .into_inner())
    }

    /// Combined vector + full-text (+ optional graph expansion) search.
    /// Convenience for [`Self::hybrid_with_options`].
    pub async fn hybrid(
        &self,
        database: &str,
        vector_index_name: &str,
        query_vector: &[f32],
        k: u32,
    ) -> Result<HybridSearchResponse> {
        self.hybrid_with_options(
            database,
            HybridOptions {
                vector_index_name: vector_index_name.into(),
                query_vector: query_vector.to_vec(),
                k: k as i32,
                ..Default::default()
            },
        )
        .await
    }

    pub async fn hybrid_with_options(
        &self,
        database: &str,
        options: HybridOptions,
    ) -> Result<HybridSearchResponse> {
        // The server refuses half a full-text leg; mirror that up front with
        // a better error.
        let fulltext_leg = (
            !options.fulltext_query.is_empty(),
            !options.fulltext_index_name.is_empty(),
        );
        if let (false, false) = fulltext_leg {
            // no leg — fine
        } else if fulltext_leg != (true, true) {
            return Err(crate::ArcadeDbError::InvalidInput {
                message: "hybrid search: the full-text leg needs both `fulltext_query` and \
                          `fulltext_index_name`"
                    .into(),
            });
        }
        // The expansion leg is ranked by traversal order and carries no
        // score — only RRF can fuse it.
        if options.expand.is_some() && options.fusion_strategy != FusionStrategy::Rrf {
            return Err(crate::ArcadeDbError::InvalidInput {
                message: "hybrid search: the graph expansion leg only runs under the RRF \
                          fusion strategy"
                    .into(),
            });
        }

        let req = HybridSearchRequest {
            database: database.into(),
            credentials: Some(self.client.creds()),
            vector_index_name: options.vector_index_name,
            query_vector: options.query_vector,
            query_indices: Vec::new(),
            k: options.k,
            ef_search: options.ef_search,
            sparse: options.sparse,
            filter: options.filter,
            fulltext_query: options.fulltext_query,
            fulltext_index_name: options.fulltext_index_name,
            fusion_strategy: options.fusion_strategy.as_str().into(),
            weights: options.weights.into_iter().collect(),
            expand: options.expand.map(|e| HybridExpand {
                edge_types: e.edge_types,
                direction: e.direction.as_str().into(),
                max_depth: e.max_depth,
            }),
            transaction: transaction_context(&options.transaction_id),
        };
        Ok(self
            .client
            .data_stub()
            .hybrid_search(self.client.add_auth_headers(tonic::Request::new(req)))
            .await
            .map_err(|e| crate::client::map_rpc_error("hybrid search", database, e))?
            .into_inner())
    }

    /// Full-text search over an existing `FULL_TEXT` index. Convenience for
    /// [`Self::full_text_with_options`].
    pub async fn full_text(
        &self,
        database: &str,
        index_name: &str,
        query_text: &str,
        limit: u32,
    ) -> Result<FullTextSearchResponse> {
        self.full_text_with_options(
            database,
            FullTextOptions {
                query_text: query_text.into(),
                index_name: index_name.into(),
                limit: limit as i32,
                ..Default::default()
            },
        )
        .await
    }

    /// Full-text search over a type's properties (no pre-named index).
    pub async fn full_text_on_type(
        &self,
        database: &str,
        type_name: &str,
        properties: &[&str],
        query_text: &str,
        limit: u32,
    ) -> Result<FullTextSearchResponse> {
        self.full_text_with_options(
            database,
            FullTextOptions {
                query_text: query_text.into(),
                type_name: type_name.into(),
                properties: properties.iter().map(|s| (*s).to_string()).collect(),
                limit: limit as i32,
                ..Default::default()
            },
        )
        .await
    }

    pub async fn full_text_with_options(
        &self,
        database: &str,
        options: FullTextOptions,
    ) -> Result<FullTextSearchResponse> {
        let req = FullTextSearchRequest {
            database: database.into(),
            credentials: Some(self.client.creds()),
            query_text: options.query_text,
            index_name: options.index_name,
            type_name: options.type_name,
            properties: options.properties,
            limit: options.limit,
            transaction: transaction_context(&options.transaction_id),
        };
        Ok(self
            .client
            .data_stub()
            .full_text_search(self.client.add_auth_headers(tonic::Request::new(req)))
            .await
            .map_err(|e| crate::client::map_rpc_error("full-text search", database, e))?
            .into_inner())
    }
}

// ---------------------------------------------------------------------------
// Hit decoding
// ---------------------------------------------------------------------------

impl SearchHit {
    /// Typed decode of the hit's record. `distance()`/`score()` (which leg
    /// ranked it) are generated accessors on the wire type.
    pub fn decode<T>(&self) -> std::result::Result<T, RecordDecodeError>
    where
        for<'r> T: TryFrom<&'r crate::GrpcRecord, Error = RecordDecodeError>,
    {
        T::try_from(self.record.as_ref().expect("hit carries a record"))
    }
}

impl VectorSearchResponse {
    /// The hits, in rank order.
    pub fn hits(&self) -> &[SearchHit] {
        &self.results
    }

    /// Typed decode of every hit's record.
    pub fn decode_hits<T>(&self) -> std::result::Result<Vec<T>, RecordDecodeError>
    where
        for<'r> T: TryFrom<&'r crate::GrpcRecord, Error = RecordDecodeError>,
    {
        self.results.iter().map(|h| h.decode()).collect()
    }
}

impl HybridSearchResponse {
    pub fn hits(&self) -> &[SearchHit] {
        &self.results
    }

    pub fn decode_hits<T>(&self) -> std::result::Result<Vec<T>, RecordDecodeError>
    where
        for<'r> T: TryFrom<&'r crate::GrpcRecord, Error = RecordDecodeError>,
    {
        self.results.iter().map(|h| h.decode()).collect()
    }
}

impl FullTextSearchResponse {
    pub fn hits(&self) -> &[SearchHit] {
        &self.results
    }

    pub fn decode_hits<T>(&self) -> std::result::Result<Vec<T>, RecordDecodeError>
    where
        for<'r> T: TryFrom<&'r crate::GrpcRecord, Error = RecordDecodeError>,
    {
        self.results.iter().map(|h| h.decode()).collect()
    }
}
