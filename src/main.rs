#![recursion_limit = "256"]
#![allow(clippy::needless_for_each)]

use crate::usage::TokenUsage;
use ::text_to_cypher::core::{
    clean_generated_cypher_response, create_genai_client_with_endpoint, discover_udfs, normalize_model_name,
};
use ::text_to_cypher::skills::{self, SkillCatalog, SkillProfile};
use ::text_to_cypher::udf::UdfError;
use actix_multipart::Multipart;
use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use actix_web::{App, HttpServer, Responder, Result, post};
use actix_web_lab::sse::{self, Sse};
use falkordb::ConfigValue;
use falkordb::FalkorConnectionInfo;
use futures_util::StreamExt;
use genai::chat::ChatMessage as GenAiChatMessage;
use moka::sync::Cache;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use tokio::sync::mpsc;
use tracing_subscriber::fmt;
use utoipa::OpenApi;
use utoipa::ToSchema;
use utoipa_swagger_ui::SwaggerUi;
use uuid::Uuid;

// Macro for functions returning ()
macro_rules! send {
    ($tx:expr, $progress:expr) => {
        match serde_json::to_string(&$progress) {
            Ok(json) => {
                let event = sse::Event::Data(sse::Data::new(json));
                if $tx.send(event).await.is_err() {
                    tracing::warn!("Client disconnected, stopping stream");
                    return;
                }
            }
            Err(e) => {
                tracing::error!("Failed to serialize progress update: {}", e);
                return;
            }
        }
    };
}

// Macro for functions returning Option<T>
macro_rules! send_option {
    ($tx:expr, $progress:expr) => {
        match serde_json::to_string(&$progress) {
            Ok(json) => {
                let event = sse::Event::Data(sse::Data::new(json));
                if $tx.send(event).await.is_err() {
                    tracing::warn!("Client disconnected, stopping stream");
                    return None;
                }
            }
            Err(e) => {
                tracing::error!("Failed to serialize progress update: {}", e);
                return None;
            }
        }
    };
}

// Macro for functions returning Result<T, ()>
macro_rules! send_result {
    ($tx:expr, $progress:expr) => {
        match serde_json::to_string(&$progress) {
            Ok(json) => {
                let event = sse::Event::Data(sse::Data::new(json));
                if $tx.send(event).await.is_err() {
                    tracing::warn!("Client disconnected, stopping stream");
                    return Err(());
                }
            }
            Err(e) => {
                tracing::error!("Failed to serialize progress update: {}", e);
                return Err(());
            }
        }
    };
}

// Macro for functions returning Result<T, ()> - same name, different internal marker
macro_rules! try_send {
    ($tx:expr, $progress:expr) => {
        match serde_json::to_string(&$progress) {
            Ok(json) => {
                let event = sse::Event::Data(sse::Data::new(json));
                if $tx.send(event).await.is_err() {
                    tracing::warn!("Client disconnected, stopping stream");
                    return Err(());
                }
            }
            Err(e) => {
                tracing::error!("Failed to serialize progress update: {}", e);
                return Err(());
            }
        }
    };
}

// Macro for functions returning String (returns empty string on error)
macro_rules! send_or_empty {
    ($tx:expr, $progress:expr) => {
        match serde_json::to_string(&$progress) {
            Ok(json) => {
                let event = sse::Event::Data(sse::Data::new(json));
                if $tx.send(event).await.is_err() {
                    tracing::warn!("Client disconnected, stopping stream");
                    return String::new();
                }
            }
            Err(e) => {
                tracing::error!("Failed to serialize progress update: {}", e);
                return String::new();
            }
        }
    };
}

// Macro for functions returning Result<T, String> (returns the failure reason on error)
macro_rules! send_or_err {
    ($tx:expr, $progress:expr) => {
        match serde_json::to_string(&$progress) {
            Ok(json) => {
                let event = sse::Event::Data(sse::Data::new(json));
                if $tx.send(event).await.is_err() {
                    tracing::warn!("Client disconnected, stopping stream");
                    return Err(String::from("client disconnected"));
                }
            }
            Err(e) => {
                tracing::error!("Failed to serialize progress update: {}", e);
                return Err(format!("failed to serialize progress update: {e}"));
            }
        }
    };
}

mod chat;
mod error;
mod formatter;
mod mcp;
mod schema;
mod template;
mod validator;

/// Re-export the library's `TokenUsage` so the binary and the shared `mcp`
/// module share a single definition (referenced as `crate::usage::TokenUsage`)
/// instead of compiling a duplicate copy of `src/usage.rs` into the bin crate.
mod usage {
    pub use ::text_to_cypher::usage::TokenUsage;
}

use chat::{ChatMessage, ChatRequest, ChatRole};
use formatter::{
    build_falkordb_async_client, format_as_json, format_as_json_with_columns, format_query_records, rows_lossy,
};
use mcp::run_mcp_server;
use template::TemplateEngine;
use validator::CypherValidator;

use crate::schema::discovery::Schema;

// Configuration structure for default values from .env file
#[derive(Debug, Clone)]
struct AppConfig {
    falkordb_connection: String,
    default_model: Option<String>,
    default_key: Option<String>,
    /// Discovered schemas keyed by (`FalkorDB` connection, graph name)
    schema_cache: SchemaCache,
    rest_port: u16,
    mcp_port: u16,
    skill_catalog: Option<SkillCatalog>,
    /// When true, the server runs `GRAPH.UDF LIST` and surfaces instance UDFs to the model.
    discover_udfs: bool,
    /// Instance-scoped cache of rendered UDF context, keyed by connection string. Holds a short TTL
    /// and negatively caches "no UDFs" so an unsupported server is only probed occasionally.
    udf_cache: Cache<String, String>,
}

static APP_CONFIG: OnceLock<AppConfig> = OnceLock::new();

/// System prompt size above which the genai chat request log is summarized instead of pretty-printed.
const CHAT_REQUEST_LOG_SUMMARY_THRESHOLD: usize = 4096;

/// Reads an environment variable, trimmed, treating a value that is empty or only whitespace
/// as unset.
///
/// Deployments often set variables without a value (`docker run -e DEFAULT_KEY=`, compose
/// `${DEFAULT_KEY}` with nothing behind it, `.env` templates). Taking "" as a real value
/// would, for example, send an empty API key that overrides the provider's own variable.
///
/// A variable exported empty still hides the same variable in `.env`: `dotenvy` never
/// overrides a variable that is already set, so the setting stays unset.
fn non_empty_env(name: &str) -> Option<String> {
    non_empty(std::env::var(name).ok())
}

/// `value` without surrounding whitespace, unless nothing is left.
fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Reads a path from an environment variable, unset when it is empty or only whitespace.
///
/// Unlike [`non_empty_env`], a path is kept exactly as given: spaces at its ends can be part
/// of a real directory name.
fn non_blank_path_env(name: &str) -> Option<String> {
    non_blank(std::env::var(name).ok())
}

/// `value` unchanged, unless it is empty or only whitespace.
fn non_blank(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

impl AppConfig {
    fn load() -> Self {
        // Load .env file if it exists, but don't fail if it doesn't
        let env_loaded = dotenvy::dotenv().is_ok();
        let falkordb_connection =
            non_empty_env("FALKORDB_CONNECTION").unwrap_or_else(|| "falkor://127.0.0.1:6379".to_string());
        // Normalized once here, so /configured-model reports the name that is actually used.
        let default_model = non_empty_env("DEFAULT_MODEL").map(|model| normalize_model_name(&model));
        let default_key = non_empty_env("DEFAULT_KEY");
        let schema_cache = SchemaCache::new(100);

        let rest_port = non_empty_env("REST_PORT").and_then(|p| p.trim().parse().ok()).unwrap_or(8080);

        let mcp_port = non_empty_env("MCP_PORT").and_then(|p| p.trim().parse().ok()).unwrap_or(3001);

        // UDF context is opt-in (the server-side UDF feature is not yet in a stable FalkorDB
        // release). Enable with DISCOVER_UDFS=true. Discovered UDFs are cached per connection with a
        // short TTL so changes (UDF LOAD/DELETE/FLUSH) are eventually picked up without per-request
        // GRAPH.UDF LIST calls.
        let discover_udfs = std::env::var("DISCOVER_UDFS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
        let udf_cache = Cache::builder()
            .time_to_live(std::time::Duration::from_mins(5))
            .max_capacity(100)
            .build();

        // Start from the built-in read-only FalkorDB skills, then let SKILLS_DIR override/extend them.
        // External skills are filtered to the read-only profile so the read-only contract holds for the
        // operator override too, not just the built-in set.
        let builtin = SkillCatalog::builtin();
        let skill_catalog = match non_blank_path_env("SKILLS_DIR") {
            Some(dir) => {
                let path = std::path::Path::new(&dir);
                match SkillCatalog::from_directory(path) {
                    Ok(catalog) if !catalog.is_empty() => {
                        let external = catalog.with_profile(SkillProfile::ReadOnly);
                        let merged = builtin.merged_with(external);
                        tracing::info!("Loaded {} skills (built-in + SKILLS_DIR {})", merged.len(), dir);
                        Some(merged)
                    }
                    Ok(_) => {
                        tracing::warn!("SKILLS_DIR set to '{dir}' but no skills were found; using built-in skills");
                        Some(builtin)
                    }
                    Err(e) => {
                        tracing::warn!("Failed to load skills from {dir}: {e}; using built-in skills");
                        Some(builtin)
                    }
                }
            }
            None => Some(builtin),
        };

        tracing::info!(
            "Loaded configuration - env_file_loaded: {}, default_model: {:?}, rest_port: {}, mcp_port: {}, skills_loaded: {}",
            env_loaded,
            default_model,
            rest_port,
            mcp_port,
            skill_catalog.as_ref().map_or(0, SkillCatalog::len),
        );

        Self {
            falkordb_connection,
            default_model,
            default_key,
            schema_cache,
            rest_port,
            mcp_port,
            skill_catalog,
            discover_udfs,
            udf_cache,
        }
    }

    fn get() -> &'static Self {
        APP_CONFIG.get_or_init(Self::load)
    }

    /// Check if MCP server should be started based on configuration completeness
    #[allow(clippy::cognitive_complexity)]
    fn should_start_mcp_server(&self) -> bool {
        // Check if both required environment variables are available
        let has_model = self.default_model.is_some();
        let has_key = self.default_key.is_some();

        let should_start = has_model && has_key;

        if should_start {
            tracing::info!("MCP server will be started: both DEFAULT_MODEL and DEFAULT_KEY are configured");
        } else if !has_model {
            tracing::warn!("MCP server not started: DEFAULT_MODEL not set");
        } else if !has_key {
            tracing::warn!("MCP server not started: DEFAULT_KEY not set");
        }

        should_start
    }
}

#[derive(Serialize, Deserialize, ToSchema, Clone)]
struct TextToCypherRequest {
    graph_name: String,
    chat_request: ChatRequest,
    model: Option<String>,
    key: Option<String>,
    falkordb_connection: Option<String>,
    /// Optional LLM provider endpoint/base URL override.
    #[serde(default, alias = "endpoint", alias = "base_url", alias = "baseUrl")]
    llm_endpoint: Option<String>,
    /// When true, returns only the validated Cypher query without executing it
    #[serde(default)]
    #[schema(default = false)]
    cypher_only: bool,
}

impl std::fmt::Debug for TextToCypherRequest {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let mut debug_struct = f.debug_struct("TextToCypherRequest");
        debug_struct
            .field("graph_name", &self.graph_name)
            .field("chat_request", &self.chat_request)
            .field("model", &self.model)
            .field("cypher_only", &self.cypher_only);

        if self.key.is_some() {
            debug_struct.field("key", &"***");
        }
        if self.falkordb_connection.is_some() {
            debug_struct.field("falkordb_connection", &"***");
        }
        if self.llm_endpoint.is_some() {
            debug_struct.field("llm_endpoint", &self.llm_endpoint);
        }

        debug_struct.finish()
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
enum Progress {
    Status(String),
    Schema(String),
    CypherQuery(String),
    CypherResult(String),
    ModelOutputChunk(String),
    Result(String),
    Confidence(u8),
    Usage(TokenUsage),
    Error(String),
}

#[derive(Serialize, Deserialize, ToSchema)]
struct ConfiguredModelResponse {
    model: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
struct ErrorResponse {
    error: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
struct GraphQueryRequest {
    data: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize, ToSchema)]
struct GraphListRequest {
    data: Vec<serde_json::Value>,
}

/// Request structure for graph deletion endpoint using Snowflake format
#[derive(Serialize, Deserialize, ToSchema)]
struct GraphDeleteRequest {
    data: Vec<serde_json::Value>,
}

/// Snowflake-format batch for `/load_csv`: `{"data": [[row, {"graph_name", "csv_file", "cypher_query"}], ...]}`.
///
/// `csv_file` must be a relative path inside `FalkorDB`'s `IMPORT_FOLDER` (`data.csv` or
/// `sub/data.csv`); `..` and absolute paths are rejected.
#[derive(Serialize, Deserialize, ToSchema, Debug)]
struct LoadCsvRequest {
    data: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize, ToSchema, Debug)]
struct EchoRequest {
    #[serde(flatten)]
    data: serde_json::Value,
}

/// Runs `handle_row` for every row of a Snowflake external-function batch and returns the
/// response body, plus the number of rows that failed.
///
/// Snowflake sends `{"data": [[row_index, argument], ...]}` and expects exactly one
/// `[row_index, result]` per input row. Rows run in order; a failed or malformed row is
/// answered with `{"error": message}`.
async fn run_snowflake_batch<F, Fut>(
    rows: &[serde_json::Value],
    mut handle_row: F,
) -> (serde_json::Value, usize)
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    let mut results = Vec::with_capacity(rows.len());
    let mut failed_rows = 0;

    for (position, row) in rows.iter().enumerate() {
        let index = snowflake_row_index(position, row);
        let outcome = match row.as_array() {
            Some(cells) if cells.len() >= 2 => handle_row(cells[1].clone()).await,
            Some(_) => Err("Data array must have at least 2 elements [index, data]".to_string()),
            None => Err("Each data entry must be an array [index, data]".to_string()),
        };

        let value = outcome.unwrap_or_else(|message| {
            tracing::error!("Snowflake row {} failed: {}", index, message);
            failed_rows += 1;
            serde_json::json!({ "error": message })
        });
        results.push(serde_json::json!([index, value]));
    }

    (serde_json::json!({ "data": results }), failed_rows)
}

/// The row index Snowflake sent as the first cell of `row`, or the row's position when the
/// row is malformed.
fn snowflake_row_index(
    position: usize,
    row: &serde_json::Value,
) -> serde_json::Value {
    row.as_array()
        .and_then(|cells| cells.first())
        .cloned()
        .unwrap_or_else(|| position.into())
}

/// The HTTP status for a processed batch of `total_rows` rows, `failed_rows` of which failed.
///
/// Snowflake treats any status other than 200 or 202 as a failure of the whole batch and
/// discards the body. Rows that succeeded may already have written to the graph, so a batch
/// with at least one successful row returns 200, with failed rows carrying `{"error": ...}`;
/// otherwise their results would be lost and a retry would repeat the writes. Only a batch in
/// which every row failed (nothing was committed, so a retry is safe) returns 400, which keeps
/// the previous status for a failed single-row request.
const fn snowflake_batch_status(
    total_rows: usize,
    failed_rows: usize,
) -> StatusCode {
    if failed_rows == total_rows {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    }
}

/// HTTP wrapper around [`run_snowflake_batch`], always with one result row per input row; see
/// [`snowflake_batch_status`] for the status.
async fn respond_to_snowflake_batch<F, Fut>(
    rows: &[serde_json::Value],
    handle_row: F,
) -> HttpResponse
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    if rows.is_empty() {
        tracing::error!("Empty data array in Snowflake request");
        return create_snowflake_error_response("Data array cannot be empty");
    }

    let (body, failed_rows) = run_snowflake_batch(rows, handle_row).await;
    HttpResponse::build(snowflake_batch_status(rows.len(), failed_rows)).json(body)
}

/// Reads a required, non-empty string field from a Snowflake row argument.
fn required_str_field(
    data: &serde_json::Value,
    field: &str,
    empty_message: &str,
) -> Result<String, String> {
    let value = data
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("Missing or invalid '{field}' field"))?;
    if value.is_empty() {
        return Err(empty_message.to_string());
    }
    Ok(value.to_string())
}

/// Returns `text` parsed as JSON, or as a JSON string when it is not valid JSON.
fn parse_json_or_string(text: String) -> serde_json::Value {
    serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
}

// Helper function to create Snowflake format error responses
fn create_snowflake_error_response(error_message: &str) -> HttpResponse {
    let error_response = serde_json::json!({
        "data": [
            [0, {"error": error_message}]
        ]
    });
    HttpResponse::BadRequest().json(error_response)
}

/// How long a discovered schema is reused. Writes made through this server clear it at once;
/// this bounds how long changes made by other clients stay invisible.
const SCHEMA_CACHE_TIME_TO_LIVE: std::time::Duration = std::time::Duration::from_secs(300);

/// How many graphs `SchemaCache` remembers individual invalidations for. Past this, it forgets
/// them all and refuses every load that started before that point instead, so requests naming
/// endless distinct graphs (e.g. deleting graphs that don't exist) can't grow it without bound.
const MAX_TRACKED_INVALIDATIONS: usize = 1024;

/// Discovered schemas keyed by (`FalkorDB` connection, graph name).
///
/// Invalidations are numbered by a counter. A load records the counter before it starts
/// discovery and publishes its result only if its graph wasn't invalidated after that. The
/// check and the insert run under the same lock as the invalidation, so a load that was in
/// flight when a graph was deleted or cleared cannot restore the old schema.
/// Clones share the same entries and invalidations.
#[derive(Debug, Clone)]
struct SchemaCache {
    entries: Cache<(String, String), String>,
    invalidations: std::sync::Arc<std::sync::Mutex<Invalidations>>,
}

#[derive(Debug, Default)]
struct Invalidations {
    /// The number of the latest invalidation.
    latest: u64,
    /// The number of each graph's latest invalidation, for graphs invalidated since `forgotten`.
    by_graph: std::collections::HashMap<String, u64>,
    /// Graphs not in `by_graph` are treated as invalidated at this number.
    forgotten: u64,
}

impl Invalidations {
    fn of(
        &self,
        graph_name: &str,
    ) -> u64 {
        self.by_graph.get(graph_name).copied().unwrap_or(self.forgotten)
    }
}

impl SchemaCache {
    fn new(max_capacity: u64) -> Self {
        Self::with_time_to_live(max_capacity, SCHEMA_CACHE_TIME_TO_LIVE)
    }

    fn with_time_to_live(
        max_capacity: u64,
        time_to_live: std::time::Duration,
    ) -> Self {
        Self {
            entries: Cache::builder().max_capacity(max_capacity).time_to_live(time_to_live).build(),
            invalidations: std::sync::Arc::default(),
        }
    }

    fn lock_invalidations(&self) -> std::sync::MutexGuard<'_, Invalidations> {
        self.invalidations.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(
        &self,
        falkordb_connection: &str,
        graph_name: &str,
    ) -> Option<String> {
        self.entries.get(&schema_cache_key(falkordb_connection, graph_name))
    }

    /// Returns the token to pass to `insert_if_current`. Call it before starting discovery.
    fn generation(&self) -> u64 {
        self.lock_invalidations().latest
    }

    /// Caches `schema` unless `graph_name` was invalidated after `generation` was read.
    /// Returns whether the schema was cached.
    fn insert_if_current(
        &self,
        falkordb_connection: &str,
        graph_name: &str,
        generation: u64,
        schema: String,
    ) -> bool {
        let invalidations = self.lock_invalidations();
        if invalidations.of(graph_name) > generation {
            return false;
        }
        self.entries.insert(schema_cache_key(falkordb_connection, graph_name), schema);
        drop(invalidations);
        true
    }

    /// Removes the cached schema of `graph_name` for every `FalkorDB` connection, including
    /// different spellings of the same connection, and discards loads already in flight.
    fn invalidate_graph(
        &self,
        graph_name: &str,
    ) {
        let mut invalidations = self.lock_invalidations();
        invalidations.latest += 1;
        let latest = invalidations.latest;
        if invalidations.by_graph.len() >= MAX_TRACKED_INVALIDATIONS && !invalidations.by_graph.contains_key(graph_name)
        {
            // Forget every graph and treat them all as invalidated now instead: a load of any
            // graph that is in flight is discarded, which only costs a repeated discovery.
            invalidations.by_graph.clear();
            invalidations.forgotten = latest;
        }
        invalidations.by_graph.insert(graph_name.to_string(), latest);
        let keys: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|(key, _)| key.1 == graph_name)
            .map(|(key, _)| (*key).clone())
            .collect();
        for key in keys {
            self.entries.invalidate(&key);
        }
        drop(invalidations);
    }
}

fn schema_cache_key(
    falkordb_connection: &str,
    graph_name: &str,
) -> (String, String) {
    (falkordb_connection.to_string(), graph_name.to_string())
}

fn process_clear_schema_cache(graph_name: &str) {
    tracing::info!("Clearing schema cache for graph: {graph_name}");
    AppConfig::get().schema_cache.invalidate_graph(graph_name);
}

fn process_clear_udf_cache() {
    tracing::info!("Clearing UDF cache");
    AppConfig::get().udf_cache.invalidate_all();
}

#[utoipa::path(
    get,
    path = "/get_schema/{graph_name}",
    params(
        ("graph_name" = String, Path, description = "Name of the graph to get schema for"),
        ("falkordb_connection" = Option<String>, Query, description = "Optional FalkorDB connection string to override default")
    ),
    responses(
        (status = 200, description = "Graph schema as JSON string", body = String)
    )
)]
#[actix_web::get("/get_schema/{graph_name}")]
async fn get_schema_endpoint(
    graph_name: actix_web::web::Path<String>,
    query: actix_web::web::Query<GetSchemaQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let graph_name = graph_name.into_inner();
    let falkordb_connection = query
        .falkordb_connection
        .as_ref()
        .unwrap_or_else(|| &AppConfig::get().falkordb_connection);

    tracing::info!("Getting schema for graph: {}", graph_name);

    match get_graph_schema_string(falkordb_connection, &graph_name).await {
        Ok(schema) => Ok(HttpResponse::Ok().json(schema)),
        Err(e) => {
            tracing::error!("Failed to get schema for graph {}: {}", graph_name, e);
            Ok(HttpResponse::InternalServerError().json(serde_json::json!({
                "error": format!("Failed to get schema: {}", e)
            })))
        }
    }
}

#[utoipa::path(
    get,
    path = "/configured-model",
    responses(
        (status = 200, description = "Configured default model", body = ConfiguredModelResponse),
        (status = 200, description = "DEFAULT_MODEL is not set", body = ErrorResponse)
    )
)]
#[actix_web::get("/configured-model")]
async fn configured_model_endpoint() -> Result<impl Responder, actix_web::Error> {
    let config = AppConfig::get();

    config.default_model.as_ref().map_or_else(
        || {
            Ok(HttpResponse::Ok().json(ErrorResponse {
                error: "DEFAULT_MODEL is not set".to_string(),
            }))
        },
        |model| Ok(HttpResponse::Ok().json(ConfiguredModelResponse { model: model.clone() })),
    )
}

#[allow(clippy::cognitive_complexity)]
#[utoipa::path(
    post,
    path = "/graph_query",
    request_body = GraphQueryRequest,
    responses(
        (status = 200, description = "Query executed successfully. Snowflake external function format: `{\"data\": [[0, {\"columns\": [...], \"data\": [[...], ...]}]]}`, with values as JSON (null as `null`, maps as objects)", body = String, content_type = "application/json"),
        (status = 400, description = "Query execution failed", body = ErrorResponse)
    )
)]
#[post("/graph_query")]
async fn graph_query_endpoint(
    req: actix_web::web::Json<GraphQueryRequest>
) -> Result<impl Responder, actix_web::Error> {
    let raw_request = req.into_inner();
    tracing::info!(
        "Received graph_query request with {} Snowflake row(s)",
        raw_request.data.len()
    );
    Ok(respond_to_snowflake_batch(&raw_request.data, graph_query_row).await)
}

/// Runs one `/graph_query` row: `{"graph_name": ..., "query": ...}`.
async fn graph_query_row(data: serde_json::Value) -> Result<serde_json::Value, String> {
    let graph_name = required_str_field(&data, "graph_name", "Graph name cannot be empty")?;
    let query = required_str_field(&data, "query", "Query cannot be empty")?;
    tracing::info!("Executing graph_query on graph {}: {}", graph_name, query);

    let json_result = graph_query(&query, &graph_name, false).await.map_err(|e| e.to_string())?;
    Ok(parse_json_or_string(json_result))
}

#[utoipa::path(
    post,
    path = "/graph_list",
    request_body = GraphListRequest,
    responses(
        (status = 200, description = "List of available graphs", body = String, content_type = "application/json"),
        (status = 400, description = "Failed to list graphs", body = ErrorResponse)
    )
)]
#[post("/graph_list")]
async fn graph_list_endpoint(req: actix_web::web::Json<GraphListRequest>) -> Result<impl Responder, actix_web::Error> {
    let raw_request = req.into_inner();
    let graphs = get_graphs_list()
        .await
        .map(|graphs| serde_json::json!(graphs))
        .map_err(|e| format!("Failed to list graphs: {e}"));
    match &graphs {
        Ok(_) => tracing::info!("Listed graphs for {} Snowflake row(s)", raw_request.data.len().max(1)),
        Err(e) => tracing::error!("{}", e),
    }

    // graph_list takes no arguments, so Snowflake sends rows holding only an index
    // ([[0], [1], ...]); answer every row with the same list
    let indexes: Vec<serde_json::Value> = if raw_request.data.is_empty() {
        vec![0.into()]
    } else {
        raw_request
            .data
            .iter()
            .enumerate()
            .map(|(position, row)| snowflake_row_index(position, row))
            .collect()
    };
    let value = graphs.as_ref().map_or_else(
        |message| serde_json::json!({ "error": message }),
        std::clone::Clone::clone,
    );
    let body = serde_json::json!({
        "data": indexes.into_iter().map(|index| serde_json::json!([index, value])).collect::<Vec<_>>()
    });
    Ok(if graphs.is_ok() {
        HttpResponse::Ok().json(body)
    } else {
        HttpResponse::BadRequest().json(body)
    })
}

#[utoipa::path(
    post,
    path = "/graph_delete",
    request_body = GraphDeleteRequest,
    responses(
        (status = 200, description = "Graph deleted successfully", body = String, content_type = "application/json"),
        (status = 400, description = "Failed to delete graph", body = ErrorResponse)
    )
)]
#[post("/graph_delete")]
async fn graph_delete_endpoint(
    req: actix_web::web::Json<GraphDeleteRequest>
) -> Result<impl Responder, actix_web::Error> {
    let raw_request = req.into_inner();
    tracing::info!(
        "Received graph_delete request with {} Snowflake row(s)",
        raw_request.data.len()
    );
    Ok(respond_to_snowflake_batch(&raw_request.data, graph_delete_row).await)
}

/// Runs one `/graph_delete` row: `{"graph_name": ...}`.
async fn graph_delete_row(data: serde_json::Value) -> Result<serde_json::Value, String> {
    let graph_name = required_str_field(&data, "graph_name", "Graph name cannot be empty")?;

    let deleted = delete_graph(&graph_name).await;
    // Invalidate whether or not the delete worked: a graph that "does not exist" may have been
    // deleted by another client, and its schema must not outlive it here. Invalidate for every
    // connection: the same database can be cached under several connection strings (e.g.
    // `falkor://` and `redis://`, `localhost` and `127.0.0.1`).
    AppConfig::get().schema_cache.invalidate_graph(&graph_name);
    match deleted {
        Ok(result) => {
            tracing::info!("Successfully deleted graph: {}", graph_name);
            tracing::debug!("Delete result: {}", result);
            Ok(serde_json::json!({
                "message": format!("Graph '{graph_name}' deleted successfully"),
                "success": true
            }))
        }
        Err(e) => Err(format!("Failed to delete graph '{graph_name}': {e}")),
    }
}

/// Largest `file` field `/graph_query_upload` accepts: 100 MiB, the largest CSV `FalkorDB`
/// itself loads. Larger fields are refused with 413 while they arrive, so an upload can't make
/// the server buffer more than this.
const MAX_UPLOAD_FILE_BYTES: usize = 100 * 1024 * 1024;

/// Largest `cypher` field `/graph_query_upload` accepts: 1 MiB. A query is copied and rewritten
/// several times before it reaches `FalkorDB`, so it gets a much smaller limit than the CSV.
const MAX_UPLOAD_QUERY_BYTES: usize = 1024 * 1024;

/// How many `/graph_query_upload` requests are read at once. Each can buffer up to
/// [`MAX_UPLOAD_FILE_BYTES`] + [`MAX_UPLOAD_QUERY_BYTES`], so this bounds the memory uploads can
/// take together; further uploads wait for a slot before their body is read.
const MAX_CONCURRENT_UPLOADS: usize = 2;

static UPLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_CONCURRENT_UPLOADS);

/// Reads a multipart field as UTF-8 text, refusing it with 413 once it exceeds `max_bytes`.
#[allow(clippy::future_not_send)]
async fn read_text_field(
    field: &mut actix_multipart::Field,
    name: &str,
    max_bytes: usize,
) -> Result<String, actix_web::Error> {
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = futures_util::stream::StreamExt::next(field).await {
        let data = chunk.map_err(|e| actix_web::error::ErrorBadRequest(format!("Failed to read field chunk: {e}")))?;
        if bytes.len() + data.len() > max_bytes {
            return Err(actix_web::error::ErrorPayloadTooLarge(format!(
                "Field '{name}' is larger than the {max_bytes}-byte upload limit"
            )));
        }
        bytes.extend_from_slice(&data);
    }
    String::from_utf8(bytes)
        .map_err(|e| actix_web::error::ErrorBadRequest(format!("Invalid UTF-8 in field '{name}': {e}")))
}

#[utoipa::path(
    post,
    path = "/graph_query_upload/{graph_name}",
    params(
        ("graph_name" = String, Path, description = "Name of the graph to execute query on")
    ),
    request_body(content = String, description = "Multipart form data with 'file' and 'cypher' fields", content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Query executed successfully with uploaded CSV", body = String, content_type = "application/json"),
        (status = 400, description = "Query execution failed or invalid form data", body = ErrorResponse),
        (status = 413, description = "The 'file' field is larger than 100 MiB or the 'cypher' field is larger than 1 MiB")
    )
)]
#[post("/graph_query_upload/{graph_name}")]
#[allow(clippy::future_not_send)]
async fn graph_query_upload_endpoint(
    graph_name: actix_web::web::Path<String>,
    mut payload: Multipart,
) -> Result<impl Responder, actix_web::Error> {
    let graph_name = graph_name.into_inner();
    // Held until the response is ready, so the buffered fields count against the limit.
    let _slot = UPLOAD_SLOTS
        .acquire()
        .await
        .map_err(|e| actix_web::error::ErrorServiceUnavailable(format!("Uploads are unavailable: {e}")))?;

    let mut csv_content: Option<String> = None;
    let mut cypher_query: Option<String> = None;

    // Process multipart data field by field
    while let Some(item) = futures_util::stream::StreamExt::next(&mut payload).await {
        let mut field =
            item.map_err(|e| actix_web::error::ErrorBadRequest(format!("Failed to read multipart field: {e}")))?;

        // Get the field name
        let field_name = field
            .content_disposition()
            .and_then(|cd| cd.get_name().map(ToString::to_string));

        match field_name.as_deref() {
            Some(name @ ("file" | "cypher")) => {
                let already_read = if name == "file" {
                    csv_content.is_some()
                } else {
                    cypher_query.is_some()
                };
                if already_read {
                    return Err(actix_web::error::ErrorBadRequest(format!(
                        "Field '{name}' appears more than once in multipart data"
                    )));
                }
                if name == "file" {
                    csv_content = Some(read_text_field(&mut field, name, MAX_UPLOAD_FILE_BYTES).await?);
                } else {
                    cypher_query = Some(read_text_field(&mut field, name, MAX_UPLOAD_QUERY_BYTES).await?);
                }
            }
            other => {
                // Fields this endpoint doesn't use are read and discarded without being buffered.
                tracing::warn!("Ignoring unexpected field in multipart data: {:?}", other);
                while let Some(chunk) = futures_util::stream::StreamExt::next(&mut field).await {
                    chunk.map_err(|e| actix_web::error::ErrorBadRequest(format!("Failed to read field chunk: {e}")))?;
                }
            }
        }
    }

    // Validate that we have both required fields
    let csv_content =
        csv_content.ok_or_else(|| actix_web::error::ErrorBadRequest("Missing 'file' field in multipart data"))?;
    let cypher_query =
        cypher_query.ok_or_else(|| actix_web::error::ErrorBadRequest("Missing 'cypher' field in multipart data"))?;

    // Execute the query with uploaded CSV data
    match graph_query_with_csv(&cypher_query, &graph_name, csv_content).await {
        Ok(json_result) => Ok(HttpResponse::Ok().content_type("application/json").body(json_result)),
        Err(e) => Ok(HttpResponse::BadRequest().json(ErrorResponse { error: e.to_string() })),
    }
}

#[utoipa::path(
    get,
    path = "/list_graphs",
    responses(
        (status = 200, description = "List of available graphs", body = Vec<String>)
    )
)]
#[actix_web::get("/list_graphs")]
async fn list_graphs_endpoint() -> Result<impl Responder, actix_web::Error> {
    match get_graphs_list().await {
        Ok(graphs) => Ok(HttpResponse::Ok().json(graphs)),
        Err(e) => {
            tracing::error!("Failed to list graphs: {}", e);
            Ok(HttpResponse::InternalServerError().json(serde_json::json!({
                "error": format!("Failed to list graphs: {}", e)
            })))
        }
    }
}

#[utoipa::path(
    post,
    path = "/clear_schema_cache/{graph_name}",
    params(
        ("graph_name" = String, Path, description = "Name of the graph to clear from cache")
    ),
    responses(
        (status = 200, description = "Schema cache cleared successfully")
    )
)]
#[post("/clear_schema_cache/{graph_name}")]
async fn clear_schema_cache(graph_name: actix_web::web::Path<String>) -> impl Responder {
    let graph_name = graph_name.into_inner();
    tracing::info!("Clearing schema cache for graph: {}", graph_name);
    process_clear_schema_cache(&graph_name);
    HttpResponse::new(StatusCode::OK)
}

#[utoipa::path(
    post,
    path = "/clear_udf_cache",
    responses(
        (status = 200, description = "UDF cache cleared successfully")
    )
)]
#[post("/clear_udf_cache")]
async fn clear_udf_cache() -> impl Responder {
    process_clear_udf_cache();
    HttpResponse::new(StatusCode::OK)
}

#[utoipa::path(
    post,
    path = "/load_csv",
    request_body = LoadCsvRequest,
    responses(
        (status = 200, description = "CSV file loaded and query executed successfully", body = String, content_type = "application/json"),
        (status = 400, description = "Invalid request format, invalid CSV file name (absolute, containing '..', a backslash, a NUL byte or a drive prefix such as 'C:'), CSV file not found, or query execution failed", body = ErrorResponse)
    )
)]
#[post("/load_csv")]
async fn load_csv_endpoint(req: actix_web::web::Json<LoadCsvRequest>) -> Result<impl Responder, actix_web::Error> {
    let raw_request = req.into_inner();
    tracing::info!(
        "Received load_csv request with {} Snowflake row(s)",
        raw_request.data.len()
    );
    log_import_folder_files().await;
    Ok(respond_to_snowflake_batch(&raw_request.data, load_csv_row).await)
}

/// Logs the files currently in `FalkorDB`'s `IMPORT_FOLDER` (diagnostics only).
async fn log_import_folder_files() {
    let Ok(connection_info) = AppConfig::get().falkordb_connection.as_str().try_into() else {
        tracing::warn!("Invalid FalkorDB connection string for listing IMPORT_FOLDER files");
        return;
    };
    let Ok(client) = build_falkordb_async_client(connection_info).await else {
        tracing::warn!("Failed to create FalkorDB client for listing IMPORT_FOLDER files");
        return;
    };
    match list_import_folder_files(&client).await {
        Ok(files) => tracing::info!("Files currently in IMPORT_FOLDER ({}): {:?}", files.len(), files),
        Err(e) => tracing::warn!("Failed to list IMPORT_FOLDER files: {}", e),
    }
}

/// Checks that a `/load_csv` file name stays inside `FalkorDB`'s `IMPORT_FOLDER`.
///
/// Only a relative path made of plain names is accepted (`data.csv`, `sub/data.csv`).
/// `..`, absolute paths, backslashes and drive prefixes (`C:`) are rejected, on every platform,
/// before the server touches the filesystem, so the endpoint can't be used to probe which
/// files exist elsewhere. Symlinks inside the folder are handled when the file is looked up:
/// a path that resolves outside the folder is reported as not found.
fn validate_csv_file_name(csv_file: &str) -> Result<(), String> {
    use std::path::{Component, Path};

    // Backslashes and drive letters are rejected on every platform: on Unix they are ordinary
    // characters, but they mean "another directory" or "another drive" to anyone reading the
    // name, and a Windows host would honour them.
    let has_windows_path_syntax = csv_file.contains('\\')
        || (csv_file.as_bytes().get(1) == Some(&b':') && csv_file.as_bytes()[0].is_ascii_alphabetic());
    let is_plain_relative_path = !csv_file.contains('\0')
        && !has_windows_path_syntax
        && Path::new(csv_file)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if is_plain_relative_path {
        Ok(())
    } else {
        Err(format!(
            "Invalid CSV file name '{csv_file}': it must be a relative path inside the import folder, without '..'"
        ))
    }
}

/// Whether `file` exists and, with every symlink resolved, lies inside `folder`.
fn resolves_inside(
    folder: &std::path::Path,
    file: &std::path::Path,
) -> bool {
    match (std::fs::canonicalize(folder), std::fs::canonicalize(file)) {
        (Ok(folder), Ok(file)) => file.starts_with(folder),
        _ => false,
    }
}

/// Runs one `/load_csv` row: `{"graph_name": ..., "csv_file": ..., "cypher_query": ...}`.
async fn load_csv_row(data: serde_json::Value) -> Result<serde_json::Value, String> {
    let csv_file = required_str_field(&data, "csv_file", "CSV file name cannot be empty")?;
    validate_csv_file_name(&csv_file)?;
    let cypher_query = required_str_field(&data, "cypher_query", "Cypher query cannot be empty")?;
    let graph_name = required_str_field(&data, "graph_name", "Graph name cannot be empty")?;
    tracing::info!(
        "Executing load_csv on graph {} with CSV file {}: {}",
        graph_name,
        csv_file,
        cypher_query
    );

    let json_result = graph_query_with_existing_csv(&cypher_query, &graph_name, &csv_file)
        .await
        .map_err(|e| e.to_string())?;
    Ok(parse_json_or_string(json_result))
}

#[utoipa::path(
    post,
    path = "/echo",
    request_body = EchoRequest,
    responses(
        (status = 200, description = "Echo back the received JSON", content_type = "application/json")
    )
)]
#[post("/echo")]
async fn echo_endpoint(req: actix_web::web::Json<serde_json::Value>) -> Result<impl Responder, actix_web::Error> {
    // Log the incoming request
    tracing::info!("Echo endpoint called");
    tracing::info!(
        "Received JSON payload: {}",
        serde_json::to_string_pretty(&*req).unwrap_or_else(|_| "Failed to serialize".to_string())
    );

    // Simply return the received JSON back
    let response = HttpResponse::Ok().json(&*req);

    tracing::info!("Echo endpoint responding with same payload");
    Ok(response)
}

#[utoipa::path(
    post,
    path = "/text_to_cypher",
    request_body = TextToCypherRequest,
    responses(
        (status = 200, description = "Stream text to Cypher conversion progress", content_type = "text/event-stream")
    )
)]
#[post("/text_to_cypher")]
async fn text_to_cypher(req: actix_web::web::Json<TextToCypherRequest>) -> Result<impl Responder, actix_web::Error> {
    let mut request = req.into_inner();
    let config = AppConfig::get();

    // Apply defaults from .env file if values are not provided
    if request.model.is_none() {
        request.model.clone_from(&config.default_model);
    }
    request.model = request.model.as_deref().map(normalize_model_name);

    if request.key.is_none() {
        request.key.clone_from(&config.default_key);
    }

    let (tx, rx) = mpsc::channel(100);

    // Ensure we have a model after applying defaults
    if request.model.is_none() {
        // Send error via SSE instead of returning HTTP error
        tokio::spawn(async move {
            let error_event = sse::Event::Data(sse::Data::new(
                serde_json::to_string(&Progress::Error(
                    "Model must be provided either in request or as DEFAULT_MODEL in .env file".to_string(),
                ))
                .unwrap_or_else(|_| r#"{"Error":"Serialization failed"}"#.to_string()),
            ));
            let _ = tx.send(error_event).await;
        });
        let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, actix_web::Error>);
        return Ok(Sse::from_stream(stream));
    }

    let model = request.model.as_ref().unwrap(); // Safe to unwrap after the check above

    let client = create_genai_client_with_endpoint(request.key.as_deref(), request.llm_endpoint.as_deref());

    // Handle service target resolution errors via SSE
    let service_target = match client.resolve_service_target(model).await {
        Ok(target) => target,
        Err(e) => {
            // Send error via SSE instead of returning HTTP error
            tokio::spawn(async move {
                let error_event = sse::Event::Data(sse::Data::new(
                    serde_json::to_string(&Progress::Error(format!("Failed to resolve service target: {e}")))
                        .unwrap_or_else(|_| r#"{"Error":"Serialization failed"}"#.to_string()),
                ));
                let _ = tx.send(error_event).await;
            });
            let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, actix_web::Error>);
            return Ok(Sse::from_stream(stream));
        }
    };

    tokio::spawn(async move {
        process_text_to_cypher_request(request, client, service_target, tx).await;
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, actix_web::Error>);

    Ok(Sse::from_stream(stream))
}

#[allow(clippy::cognitive_complexity)]
async fn process_text_to_cypher_request(
    request: TextToCypherRequest,
    client: genai::Client,
    service_target: genai::ServiceTarget,
    tx: mpsc::Sender<sse::Event>,
) {
    tracing::info!("Processing text to Cypher request: {request:?}");

    let model = request
        .model
        .as_ref()
        .expect("Model should be available after applying defaults");

    let falkordb_connection = request
        .clone()
        .falkordb_connection
        .unwrap_or_else(|| AppConfig::get().falkordb_connection.clone());

    // Resolve instance UDF context once per request (cached, opt-in). Reused for self-healing.
    let udfs = resolve_udf_context(&falkordb_connection).await;

    // Step 1: Send processing status
    send_processing_status(&request, &service_target, &tx).await;

    // Step 2: Discover schema
    let Some(schema) = get_or_discover_schema(&falkordb_connection, &request.graph_name, &tx).await else {
        send!(tx, Progress::Error("Failed to discover schema".to_string()));
        return;
    };

    // Track token usage across every LLM call made for this request.
    let mut token_usage = TokenUsage::new();

    // Step 3: Generate and execute cypher query with self-healing retry
    let Some(initial_query) =
        generate_cypher_query(&request, &schema, &udfs, &client, model, &tx, &mut token_usage).await
    else {
        return;
    };
    let mut executed_query = initial_query.clone();

    // If cypher_only is true, stop here and return just the validated query
    if request.cypher_only {
        tracing::info!("cypher_only mode: returning query without execution");
        send!(tx, Progress::Usage(token_usage));
        send!(tx, Progress::Result(executed_query));
        return;
    }

    // Step 4: Execute the query and get results, with self-healing on failure
    let first_attempt =
        execute_cypher_query(&executed_query, &request.graph_name, falkordb_connection.as_str(), &tx).await;
    let query_result = match first_attempt {
        Err(()) => return,
        Ok(Ok(result)) => result,
        Ok(Err(error_msg)) => {
            // Try self-healing: regenerate query with error feedback
            tracing::info!("First query execution failed, attempting self-healing...");
            send!(tx, Progress::Status(format!("{error_msg}. Attempting self-healing...")));

            // Attempt to get a fixed query with the actual database error as context
            let healing = attempt_query_self_healing(
                &request,
                &schema,
                &executed_query,
                &error_msg,
                &client,
                model,
                &udfs,
                &tx,
                &mut token_usage,
            )
            .await;
            match healing {
                Ok(fixed_query) => {
                    // Try executing the fixed query
                    let healed_attempt =
                        execute_cypher_query(&fixed_query, &request.graph_name, falkordb_connection.as_str(), &tx)
                            .await;
                    match healed_attempt {
                        Err(()) => return,
                        Ok(Ok(result)) => {
                            tracing::info!("Self-healed query executed successfully");
                            send!(tx, Progress::Status(String::from("Self-healing successful")));
                            executed_query = fixed_query;
                            result
                        }
                        Ok(Err(healed_error)) => {
                            tracing::error!("Self-healing failed: {}", healed_error);
                            send!(tx, Progress::Usage(token_usage));
                            send!(
                                tx,
                                Progress::Error(format!(
                                    "{healed_error} (after self-healing; the original query failed with: {error_msg})"
                                ))
                            );
                            return;
                        }
                    }
                }
                Err(reason) => {
                    tracing::error!("Self-healing failed: {}", reason);
                    send!(tx, Progress::Usage(token_usage));
                    send!(
                        tx,
                        Progress::Error(format!("{error_msg} (self-healing failed: {reason})"))
                    );
                    return;
                }
            }
        }
    };

    // Step 5: Generate final answer using AI
    generate_final_answer(
        &request,
        &executed_query,
        &query_result,
        &client,
        model,
        &tx,
        &mut token_usage,
    )
    .await;
}

/// Validates a query and returns it if valid, or the joined validation errors otherwise.
///
/// It does not send an `Error` event: a failed validation is followed by a retry, and whether
/// the failure ends the request is the caller's decision.
fn validate_and_log_query(query: &str) -> Result<String, String> {
    let validation_result = CypherValidator::validate(query);

    if !validation_result.is_valid {
        tracing::warn!("Query failed validation: {:?}", validation_result.errors);
        return Err(validation_result.errors.join("; "));
    }

    // Log any warnings even if query is valid
    if !validation_result.warnings.is_empty() {
        tracing::info!("Query validation warnings: {:?}", validation_result.warnings);
    }

    Ok(query.to_string())
}

/// The follow-up message that asks the model to fix a query the database rejected.
fn self_healing_feedback(error_message: &str) -> String {
    format!(
        "The previous query failed with error: {error_message}. Please generate a corrected Cypher query that fixes this error and follows the schema more closely."
    )
}

/// Attempts to self-heal a failed query by regenerating with error context.
///
/// Returns the validated replacement query, or `Err` with the reason self-healing failed.
/// It sends no `Error` event, so the caller can report the original and the retry failure
/// together in one terminal event.
#[allow(clippy::cognitive_complexity)]
#[allow(clippy::too_many_arguments)]
async fn attempt_query_self_healing(
    request: &TextToCypherRequest,
    schema: &str,
    failed_query: &str,
    error_message: &str,
    client: &genai::Client,
    model: &str,
    udfs: &str,
    tx: &mpsc::Sender<sse::Event>,
    token_usage: &mut TokenUsage,
) -> Result<String, String> {
    tracing::info!("Attempting to self-heal failed query: {}", failed_query);

    // Create a feedback message with specific error context
    let mut retry_request = request.chat_request.clone();
    retry_request.messages.push(ChatMessage {
        role: ChatRole::Assistant,
        content: failed_query.to_string(),
    });
    retry_request.messages.push(ChatMessage {
        role: ChatRole::User,
        content: self_healing_feedback(error_message),
    });

    // Generate new query using the same skill-loading path as the initial request.
    let skill_catalog = AppConfig::get().skill_catalog.as_ref();
    let retry_query = execute_chat_with_skills(
        client,
        model,
        &retry_request,
        schema,
        skill_catalog,
        udfs,
        tx,
        token_usage,
    )
    .await?;

    if retry_query.trim().is_empty() || retry_query.trim() == "NO ANSWER" {
        tracing::warn!("Self-healing failed: no valid query generated");
        return Err(String::from("no valid query was generated"));
    }

    let clean_query = clean_generated_cypher_response(&retry_query);

    // Validate the regenerated query using shared validation logic
    let validated = validate_and_log_query(&clean_query)
        .map_err(|errors| format!("the regenerated query failed validation: {errors}"))?;
    send_or_err!(tx, Progress::CypherQuery(format!("Fixed: {validated}")));
    Ok(validated)
}

/// Resolve the rendered UDF context block for the server, honoring `DISCOVER_UDFS` and the
/// instance-scoped UDF cache.
///
/// Returns an empty string when discovery is disabled, when the server does not support UDFs, or on
/// any transport error — so UDF resolution never fails a request. Successful results and the stable
/// "unsupported" result are cached per connection (short TTL); transient transport failures are not
/// cached, so the next request retries discovery.
async fn resolve_udf_context(falkordb_connection: &str) -> String {
    let config = AppConfig::get();
    if !config.discover_udfs {
        return String::new();
    }

    let cache = config.udf_cache.clone();
    if let Some(cached) = cache.get(falkordb_connection) {
        return cached;
    }

    match discover_udfs(falkordb_connection).await {
        Ok(catalog) => {
            let rendered = catalog.render();
            cache.insert(falkordb_connection.to_string(), rendered.clone());
            rendered
        }
        Err(UdfError::Unsupported) => {
            tracing::debug!("FalkorDB instance does not support UDFs; skipping UDF context");
            // Negative-cache the stable "unsupported" result so we don't probe every request.
            cache.insert(falkordb_connection.to_string(), String::new());
            String::new()
        }
        Err(UdfError::Transport(message)) => {
            // Transient failure: do NOT cache, so the next request can retry discovery.
            tracing::warn!("UDF discovery failed; continuing without UDF context");
            tracing::debug!("UDF discovery failure detail: {message}");
            String::new()
        }
    }
}

async fn get_or_discover_schema(
    falkordb_connection: &str,
    graph_name: &str,
    tx: &mpsc::Sender<sse::Event>,
) -> Option<String> {
    let cache = &AppConfig::get().schema_cache;
    let schema = if let Some(schema) = cache.get(falkordb_connection, graph_name) {
        schema
    } else {
        let generation = cache.generation();
        let Ok(schema) = discover_and_send_schema(falkordb_connection, graph_name, tx).await else {
            return None;
        };
        cache.insert_if_current(falkordb_connection, graph_name, generation, schema.clone());
        schema
    };
    send_option!(tx, Progress::Schema(schema.clone()));
    Some(schema)
}

#[allow(clippy::cognitive_complexity)]
async fn generate_cypher_query(
    request: &TextToCypherRequest,
    schema: &str,
    udfs: &str,
    client: &genai::Client,
    model: &str,
    tx: &mpsc::Sender<sse::Event>,
    token_usage: &mut TokenUsage,
) -> Option<String> {
    let skill_catalog = AppConfig::get().skill_catalog.as_ref();

    send_option!(
        tx,
        Progress::Status(String::from("Generating Cypher query using schema ..."))
    );

    let query = match execute_chat_with_skills(
        client,
        model,
        &request.chat_request,
        schema,
        skill_catalog,
        udfs,
        tx,
        token_usage,
    )
    .await
    {
        Ok(query) => query,
        Err(error_msg) => {
            tracing::error!("Query generation failed: {}", error_msg);
            send_option!(tx, Progress::Usage(*token_usage));
            send_option!(tx, Progress::Error(error_msg));
            return None;
        }
    };

    if query.trim().is_empty() || query.trim() == "NO ANSWER" {
        tracing::warn!("No query generated from AI model");
        send_option!(tx, Progress::Usage(*token_usage));
        send_option!(tx, Progress::Error("No valid query was generated".to_string()));
        return None;
    }

    let clean_query = clean_generated_cypher_response(&query);

    // Validate the generated query using shared validation logic
    if let Err(error_feedback) = validate_and_log_query(&clean_query) {
        send_option!(
            tx,
            Progress::Status(format!(
                "Query validation failed ({error_feedback}), attempting to regenerate..."
            ))
        );

        // Try to regenerate with error feedback
        let retry_request = append_validation_feedback(&request.chat_request, &clean_query, &error_feedback);
        let retry_query = execute_chat_with_skills(
            client,
            model,
            &retry_request,
            schema,
            skill_catalog,
            udfs,
            tx,
            token_usage,
        )
        .await
        .unwrap_or_else(|error_msg| {
            // Not terminal: the original query is still used below.
            tracing::warn!("Query regeneration failed: {}", error_msg);
            String::new()
        });

        if !retry_query.trim().is_empty() && retry_query.trim() != "NO ANSWER" {
            let retry_clean = clean_generated_cypher_response(&retry_query);

            // Use shared validation for retry as well
            if let Ok(validated) = validate_and_log_query(&retry_clean) {
                tracing::info!("Retry query passed validation");
                send_option!(tx, Progress::CypherQuery(validated.clone()));
                return Some(validated);
            }
        }

        // If retry failed, still use original but warn
        send_option!(
            tx,
            Progress::Status(String::from("Warning: Query validation issues detected"))
        );
    }

    send_option!(tx, Progress::CypherQuery(clean_query.clone()));
    Some(clean_query)
}

/// Runs the generated query and streams its progress.
///
/// Returns `Err(())` when the client disconnected (stop processing), `Ok(Err(message))` when the
/// database rejected the query, and `Ok(Ok(result))` on success.
#[allow(clippy::cognitive_complexity)]
async fn execute_cypher_query(
    query: &str,
    graph_name: &str,
    falkordb_connection: &str,
    tx: &mpsc::Sender<sse::Event>,
) -> Result<Result<String, String>, ()> {
    send_result!(tx, Progress::Status(String::from("Executing Cypher query...")));
    tracing::info!("Executing Cypher Query: {}", query);

    match execute_query(query, graph_name, falkordb_connection, true).await {
        Ok(result) => {
            tracing::info!("Query executed successfully, result: {}", result);
            send_result!(tx, Progress::CypherResult(result.clone()));
            Ok(Ok(result))
        }
        Err(e) => {
            // `execute_query` already prefixes the message with "Query execution failed: ".
            // No Error event here: the caller may still recover through self-healing, and
            // clients treat an Error event as the final outcome of the request.
            let error_msg = e.to_string();
            tracing::warn!("{}", error_msg);
            Ok(Err(error_msg))
        }
    }
}

async fn generate_final_answer(
    request: &TextToCypherRequest,
    query: &str,
    query_result: &str,
    client: &genai::Client,
    model: &str,
    tx: &mpsc::Sender<sse::Event>,
    token_usage: &mut TokenUsage,
) {
    send!(
        tx,
        Progress::Status(String::from(
            "Generating answer from chat history and Cypher output using AI model..."
        ))
    );

    let genai_chat_request = generate_answer_chat_request(&request.chat_request, query, query_result);
    execute_chat_stream(client, model, genai_chat_request, tx, token_usage).await;
}

/// Runs a Cypher query and returns the result as `{"columns": [...], "data": [[...], ...]}` JSON.
#[allow(dead_code)]
async fn graph_query(
    query: &str,
    graph_name: &str,
    read_only: bool,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = AppConfig::get()
        .falkordb_connection
        .as_str()
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;
    let graph = graph_name.to_string();
    let query = query.to_string();

    // Run the FalkorDB operations in a blocking context
    let result =
        tokio::task::spawn_blocking(move || execute_query_with_columns_blocking(&client, &graph, &query, read_only))
            .await
            .map_err(|e| format!("Failed to execute blocking task: {e}"))?;

    let json_result = match result {
        Ok((columns, records, changed)) => {
            if changed {
                // The query may have added or removed labels, relationship types or properties.
                AppConfig::get().schema_cache.invalidate_graph(graph_name);
            }
            format_as_json_with_columns(&columns, &records)
        }
        Err(e) => {
            let error_msg = format!("Query execution failed: {e}");
            return Err(error_msg.into());
        }
    };
    Ok(json_result)
}

async fn graph_query_with_csv(
    query: &str,
    graph_name: &str,
    csv_content: String,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!(
        "graph_query_with_csv called with graph_name: {}, query length: {}, csv_content length: {}",
        graph_name,
        query.len(),
        csv_content.len()
    );

    let connection_info: FalkorConnectionInfo = AppConfig::get()
        .falkordb_connection
        .as_str()
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let graph_name = graph_name.to_string();
    let query = query.to_string();

    // replace filename in the query with a random uuid.
    let uuid = Uuid::new_v4().to_string();
    let filename = format!("{uuid}.csv");
    let query = rewrite_csv_uris(&query, &filename);

    tracing::info!("Extracted CSV filename from query: {filename}");
    tracing::debug!("query is: {query}");

    // Run the FalkorDB operations in a blocking context
    let imported_graph = graph_name.clone();
    let result = tokio::task::spawn_blocking(move || {
        execute_query_with_csv_import_blocking(&client, &graph_name, &query, &csv_content, &filename)
    })
    .await
    .map_err(|e| format!("Failed to execute blocking task: {e}"))?;

    let json_result = match result {
        Ok(records) => {
            // CSV imports exist to add data, so the graph's schema may have changed.
            AppConfig::get().schema_cache.invalidate_graph(&imported_graph);
            format_as_json(&records)
        }
        Err(e) => {
            let error_msg = format!("Query execution failed: {e}");
            return Err(error_msg.into());
        }
    };
    Ok(json_result)
}

/// Points every `file://….csv` URI in `query` at `filename`.
///
/// A URI is a whole single- or double-quoted string literal that starts with `file://` and
/// ends with `.csv` (in any case) at its closing quote. The path may contain spaces, escaped quotes and
/// earlier `.csv` segments (`people.csv.csv`, `exports.csv/people.csv`); text outside the
/// literal (another `.csv` mention, closing brackets, ...) is left alone.
///
/// The query is scanned token by token, left to right: string literals, backtick-quoted
/// identifiers and comments are each consumed whole, so a quote character inside one of them
/// never starts a new literal. Only a complete string literal is a candidate, which keeps
/// `RETURN "'file://b.csv'"` (a URI-like note inside a double-quoted string) unchanged.
///
/// `filename` is inserted literally: `$` in it is not treated as a capture-group reference, and
/// `\\` and the literal's own quote are escaped so the name cannot end the string literal.
fn rewrite_csv_uris(
    query: &str,
    filename: &str,
) -> String {
    static TOKEN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = TOKEN.get_or_init(|| {
        Regex::new(concat!(
            // `(?s:.)`: an escape may be followed by a line break, which plain `.` excludes
            r#"(?P<str>'(?:[^'\\]|\\(?s:.))*'|"(?:[^"\\]|\\(?s:.))*")"#,
            r"|`(?:[^`]|``)*`",
            r"|//[^\r\n]*",
            r"|(?s:/\*.*?\*/)",
        ))
        .expect("valid Cypher token regex")
    });
    re.replace_all(query, |caps: &regex::Captures| {
        let token = &caps[0];
        let Some(literal) = caps.name("str") else {
            return token.to_string();
        };
        let literal = literal.as_str();
        let (quote, body) = (&literal[..1], &literal[1..literal.len() - 1]);
        let has_csv_extension = body
            .len()
            .checked_sub(4)
            .is_some_and(|start| body.as_bytes()[start..].eq_ignore_ascii_case(b".csv"));
        if !(body.starts_with("file://") && has_csv_extension) {
            return token.to_string();
        }
        let escaped = filename.replace('\\', "\\\\").replace(quote, &format!("\\{quote}"));
        format!("{quote}file://{escaped}{quote}")
    })
    .into_owned()
}

async fn graph_query_with_existing_csv(
    query: &str,
    graph_name: &str,
    csv_filename: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!(
        "graph_query_with_existing_csv called with graph_name: {}, query: {}, csv_filename: {}",
        graph_name,
        query,
        csv_filename
    );

    let connection_info: FalkorConnectionInfo = AppConfig::get()
        .falkordb_connection
        .as_str()
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let graph_name = graph_name.to_string();
    let csv_filename = csv_filename.to_string();

    // Replace filename patterns in the query with the actual CSV filename
    let updated_query = rewrite_csv_uris(query, &csv_filename);

    tracing::info!("Original query: {}", query);
    tracing::info!("Updated query with actual filename: {}", updated_query);

    // Run the FalkorDB operations in a blocking context
    let imported_graph = graph_name.clone();
    let result = tokio::task::spawn_blocking(move || {
        execute_query_with_existing_csv_blocking(&client, &graph_name, &updated_query, &csv_filename)
    })
    .await
    .map_err(|e| format!("Failed to execute blocking task: {e}"))?;

    let json_result = match result {
        Ok(records) => {
            // CSV imports exist to add data, so the graph's schema may have changed.
            AppConfig::get().schema_cache.invalidate_graph(&imported_graph);
            format_as_json(&records)
        }
        Err(e) => {
            let error_msg = format!("Query execution failed: {e}");
            return Err(error_msg.into());
        }
    };
    Ok(json_result)
}

async fn execute_query(
    query: &str,
    graph_name: &str,
    falkordb_connection: &str,
    read_only: bool,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = falkordb_connection
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let graph_name = graph_name.to_string();
    let query = query.to_string();

    // Run the FalkorDB operations in a blocking context
    let result = tokio::task::spawn_blocking(move || execute_query_blocking(&client, &graph_name, &query, read_only))
        .await
        .map_err(|e| format!("Failed to execute blocking task: {e}"))?;

    let formatted_result = match result {
        Ok(records) => format_query_records(&records),
        Err(e) => {
            return Err(format!("Query execution failed: {e}").into());
        }
    };

    Ok(formatted_result)
}

async fn get_graph_schema_string(
    falkordb_connection: &str,
    graph_name: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let cache = &AppConfig::get().schema_cache;

    // Check cache first
    if let Some(cached_schema) = cache.get(falkordb_connection, graph_name) {
        return Ok(cached_schema);
    }

    // If not in cache, discover it
    let generation = cache.generation();
    let schema = discover_graph_schema(falkordb_connection, graph_name).await?;
    let schema_json = serde_json::to_string(&schema).map_err(|e| format!("Failed to serialize schema: {e}"))?;

    // Cache the result, unless the graph was invalidated while discovery ran
    cache.insert_if_current(falkordb_connection, graph_name, generation, schema_json.clone());

    Ok(schema_json)
}

async fn get_graphs_list() -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = AppConfig::get()
        .falkordb_connection
        .as_str()
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    // Call the async version directly
    let graphs = client.list_graphs().await.map_err(|e| format!("Failed to list graphs: {e}"))?;
    Ok(graphs)
}

/// Deletes a graph from `FalkorDB`
///
/// # Arguments
///
/// * `graph_name` - The name of the graph to delete
///
/// # Returns
///
/// * `Result<String, Box<dyn std::error::Error + Send + Sync>>` - Success message or error
///
/// # Errors
///
/// This function will return an error if:
/// - The connection to `FalkorDB` fails
/// - The graph deletion operation fails
/// - The graph does not exist
async fn delete_graph(graph_name: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = AppConfig::get()
        .falkordb_connection
        .as_str()
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let graph_name_owned = graph_name.to_string();

    // Run the FalkorDB operations in a blocking context
    tokio::task::spawn_blocking(move || {
        // Create a new Tokio runtime for this blocking operation
        let rt = tokio::runtime::Runtime::new().map_err(|e| format!("Failed to create runtime: {e}"))?;

        rt.block_on(async {
            // GRAPH.DELETE on a missing graph (or a key that isn't a graph) is refused by the
            // server, but the falkordb client returns that refusal as a success value. Check that
            // the graph exists first so a wrong name is reported instead of a false success.
            let graphs = client.list_graphs().await.map_err(|e| format!("Failed to list graphs: {e}"))?;
            if !graphs.iter().any(|name| name == &graph_name_owned) {
                return Err(format!("Graph '{graph_name_owned}' does not exist").into());
            }

            let mut graph = client.select_graph(&graph_name_owned);
            graph.delete().await.map_err(|e| format!("Failed to delete graph: {e}"))?;

            Ok::<String, Box<dyn std::error::Error + Send + Sync>>(format!(
                "Graph '{graph_name_owned}' deleted successfully"
            ))
        })
    })
    .await
    .map_err(|e| format!("Failed to execute blocking task: {e}"))?
}

/// Runs a query on a blocking thread and returns only the result rows.
fn execute_query_blocking(
    client: &falkordb::FalkorAsyncClient,
    graph_name: &str,
    query: &str,
    read_only: bool,
) -> Result<Vec<Vec<falkordb::FalkorValue>>, Box<dyn std::error::Error + Send + Sync>> {
    execute_query_with_columns_blocking(client, graph_name, query, read_only)
        .map(|(_columns, records, _changed)| records)
}

/// Same as [`execute_query_blocking`], but also returns the column names of the result and
/// whether the query changed the graph (see [`query_changed_graph`]).
#[allow(clippy::type_complexity)]
fn execute_query_with_columns_blocking(
    client: &falkordb::FalkorAsyncClient,
    graph_name: &str,
    query: &str,
    read_only: bool,
) -> Result<(Vec<String>, Vec<Vec<falkordb::FalkorValue>>, bool), Box<dyn std::error::Error + Send + Sync>> {
    // Create a new Tokio runtime for this blocking operation
    let rt = tokio::runtime::Runtime::new().map_err(|e| format!("Failed to create runtime: {e}"))?;

    rt.block_on(async {
        let mut graph = client.select_graph(graph_name);
        let query_result = if read_only {
            graph.ro_query(query).execute().await.map_err(|e| e.to_string())?
        } else {
            graph.query(query).execute().await.map_err(|e| e.to_string())?
        };

        let columns = query_result.header.to_vec();
        let changed = query_changed_graph(&query_result.stats);
        Ok((columns, rows_lossy(query_result.data), changed))
    })
}

/// Whether a query changed the graph, judged from `FalkorDB`'s statistics for it.
///
/// Every statistic except the timing and plan-cache ones counts a change ("Nodes created: 1",
/// "Labels added: 1", "Properties set: 2", ...), so any non-zero one means the graph, and
/// possibly its schema, changed.
fn query_changed_graph(stats: &[String]) -> bool {
    stats.iter().any(|stat| {
        let Some((name, value)) = stat.split_once(':') else {
            return false;
        };
        let name = name.trim();
        let is_change_counter =
            !name.eq_ignore_ascii_case("Cached execution") && !name.to_ascii_lowercase().contains("execution time");
        is_change_counter && value.trim().parse::<f64>().is_ok_and(|count| count != 0.0)
    })
}

fn execute_query_with_csv_import_blocking(
    client: &falkordb::FalkorAsyncClient,
    graph_name: &str,
    query: &str,
    csv_content: &str,
    filename: &str,
) -> Result<Vec<Vec<falkordb::FalkorValue>>, Box<dyn std::error::Error + Send + Sync>> {
    use std::fs;
    use std::path::PathBuf;

    // Create a new Tokio runtime for this blocking operation
    let rt = tokio::runtime::Runtime::new().map_err(|e| format!("Failed to create runtime: {e}"))?;

    rt.block_on(async {
        // Get the IMPORT_FOLDER using graph.config get IMPORT_FOLDER
        let import_folder = get_import_folder(client).await?;
        tracing::info!("FalkorDB IMPORT_FOLDER config: {}", import_folder);

        // Check current user and directory permissions
        let current_user = std::env::var("USER").unwrap_or_else(|_| "unknown".to_string());
        tracing::info!("Running as user: {}", current_user);

        // Check if import folder exists and its permissions
        let path = PathBuf::from(&import_folder);
        if path.exists() {
            tracing::info!("IMPORT_FOLDER already exists: {}", import_folder);
            if let Ok(metadata) = fs::metadata(&import_folder) {
                tracing::info!("IMPORT_FOLDER permissions: {:?}", metadata.permissions());
            }
        } else {
            tracing::info!("IMPORT_FOLDER does not exist, attempting to create: {}", import_folder);
            fs::create_dir_all(&import_folder).map_err(|e| {
                tracing::error!("Failed to create IMPORT_FOLDER '{}': {}", import_folder, e);
                format!("Failed to create IMPORT_FOLDER: {e}")
            })?;
            tracing::info!("Successfully created IMPORT_FOLDER: {}", import_folder);
        }

        tracing::info!("Using IMPORT_FOLDER: {}", import_folder);
        // Create the full file path
        let file_path = PathBuf::from(&import_folder).join(filename);

        tracing::info!("Full file path for CSV import: {:?}", file_path);

        // Write CSV content to the import folder
        fs::write(&file_path, csv_content).map_err(|e| format!("Failed to write CSV file to import folder: {e}"))?;
        tracing::info!("CSV file written to import folder: {:?}", file_path);

        // Execute the query (no need to modify the query as the file is now in the correct location)
        let mut graph = client.select_graph(graph_name);
        let query_result = graph.query(query).execute().await;

        // Remove the temporary file whether or not the query succeeded, so failed
        // uploads do not accumulate in the IMPORT_FOLDER
        tracing::info!("Cleaning up CSV file: {:?}", file_path);
        if let Err(e) = fs::remove_file(&file_path) {
            tracing::warn!("Failed to remove CSV file from import folder: {}", e);
        }

        let query_result = query_result.map_err(|e| e.to_string())?;

        tracing::info!("Query {query} executed, processing results...");

        let records = rows_lossy(query_result.data);

        tracing::info!(
            "Query executed successfully with CSV import, records count: {}",
            records.len()
        );

        Ok(records)
    })
}

fn execute_query_with_existing_csv_blocking(
    client: &falkordb::FalkorAsyncClient,
    graph_name: &str,
    query: &str,
    csv_filename: &str,
) -> Result<Vec<Vec<falkordb::FalkorValue>>, Box<dyn std::error::Error + Send + Sync>> {
    use std::path::PathBuf;

    // Create a new Tokio runtime for this blocking operation
    let rt = tokio::runtime::Runtime::new().map_err(|e| format!("Failed to create runtime: {e}"))?;

    rt.block_on(async {
        // Get the IMPORT_FOLDER using graph.config get IMPORT_FOLDER
        let import_folder = get_import_folder(client).await?;
        tracing::info!("FalkorDB IMPORT_FOLDER config: {}", import_folder);

        // Create the full file path
        let file_path = PathBuf::from(&import_folder).join(csv_filename);
        tracing::info!("Expected CSV file path: {:?}", file_path);

        // Check that the file exists and, once links are resolved, is still inside the import
        // folder: a symlink placed in the folder could otherwise point anywhere. A file outside
        // gets the same answer as a missing one, so nothing is revealed about it.
        let inside_import_folder = resolves_inside(std::path::Path::new(&import_folder), &file_path);
        if !inside_import_folder {
            // The import folder is only logged: the client doesn't need the server's paths.
            tracing::error!("CSV file '{csv_filename}' not found in IMPORT_FOLDER '{import_folder}'");
            return Err(format!("CSV file '{csv_filename}' not found in the import folder").into());
        }

        tracing::info!("CSV file found at: {:?}", file_path);

        match std::fs::metadata(&file_path) {
            Ok(metadata) => {
                tracing::info!("CSV file '{}' size: {} bytes", csv_filename, metadata.len());
            }
            Err(e) => {
                tracing::warn!("Failed to read CSV file '{}' metadata: {}", csv_filename, e);
                // Continue with execution even if reading metadata fails.
            }
        }

        // Execute the query (the file is already in the correct location)
        let mut graph = client.select_graph(graph_name);
        let query_result = graph.query(query).execute().await.map_err(|e| e.to_string())?;

        tracing::info!("Query {query} executed, processing results...");

        let records = rows_lossy(query_result.data);

        tracing::info!(
            "Query executed successfully with existing CSV file, records count: {}",
            records.len()
        );

        Ok(records)
    })
}

#[allow(clippy::cognitive_complexity)]
async fn get_import_folder(
    client: &falkordb::FalkorAsyncClient
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // First check if IMPORT_FOLDER environment variable is defined
    if let Some(env_import_folder) = non_blank_path_env("IMPORT_FOLDER") {
        tracing::info!("IMPORT_FOLDER found in environment variable");
        tracing::info!("Using IMPORT_FOLDER from environment: {}", env_import_folder);
        return Ok(env_import_folder);
    }

    // Fall back to existing logic - query FalkorDB configuration
    tracing::info!("IMPORT_FOLDER not found in environment, attempting to get from FalkorDB configuration");
    let values = client.config_get("IMPORT_FOLDER").await.map_err(|e| {
        tracing::error!("Failed to get IMPORT_FOLDER config from FalkorDB: {}", e);
        format!("Failed to get IMPORT_FOLDER from FalkorDB: {e}")
    })?;

    tracing::info!("Received FalkorDB config values: {:?}", values);

    let config_value: ConfigValue = values
        .get("IMPORT_FOLDER")
        .cloned()
        .ok_or("IMPORT_FOLDER not found in FalkorDB config response")?;

    match config_value {
        ConfigValue::String(s) => {
            tracing::info!(
                "Successfully retrieved IMPORT_FOLDER from FalkorDB configuration: {}",
                s
            );
            Ok(s)
        }
        ConfigValue::Int64(_) => {
            tracing::error!("IMPORT_FOLDER from FalkorDB is not a string");
            Err("IMPORT_FOLDER from FalkorDB is not a string".into())
        }
    }
}

async fn list_import_folder_files(
    client: &falkordb::FalkorAsyncClient
) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    use std::fs;

    tracing::info!("Attempting to list files in IMPORT_FOLDER");
    let import_folder = get_import_folder(client).await?;
    tracing::info!("IMPORT_FOLDER path: {}", import_folder);

    let entries = fs::read_dir(&import_folder).map_err(|e| {
        tracing::error!("Failed to read IMPORT_FOLDER directory '{}': {}", import_folder, e);
        format!("Failed to read IMPORT_FOLDER directory: {e}")
    })?;

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {e}"))?;
        let path = entry.path();

        if path.is_file()
            && let Some(file_name) = path.file_name().and_then(|name| name.to_str())
        {
            files.push(file_name.to_string());
        }
    }

    files.sort(); // Sort alphabetically for consistent output
    tracing::info!("Found {} files in IMPORT_FOLDER: {:?}", files.len(), files);

    Ok(files)
}

/// Appends validation feedback to a chat request for query regeneration
fn append_validation_feedback(
    chat_request: &ChatRequest,
    failed_query: &str,
    error_message: &str,
) -> ChatRequest {
    let mut messages = chat_request.messages.clone();

    // Add the failed query as an assistant message
    messages.push(ChatMessage {
        role: ChatRole::Assistant,
        content: failed_query.to_string(),
    });

    // Add validation error as user feedback
    messages.push(ChatMessage {
        role: ChatRole::User,
        content: format!(
            "The previous query has validation errors: {error_message}. Please generate a corrected Cypher query."
        ),
    });

    ChatRequest { messages }
}

#[must_use]
fn generate_create_cypher_query_chat_request_with_skills(
    chat_request: &ChatRequest,
    ontology: &str,
    skill_catalog: Option<&SkillCatalog>,
    udfs: &str,
    use_tools: bool,
    model: &str,
) -> genai::chat::ChatRequest {
    let mut chat_req = genai::chat::ChatRequest::default();
    for (index, message) in chat_request.messages.iter().enumerate() {
        let is_last_user_message = index == chat_request.messages.len() - 1 && message.role == ChatRole::User;

        let genai_message = match message.role {
            ChatRole::User => {
                if is_last_user_message {
                    // Special processing for the last user message
                    let processed_content = process_last_user_message(&message.content);
                    genai::chat::ChatMessage::user(processed_content)
                } else {
                    genai::chat::ChatMessage::user(message.content.clone())
                }
            }
            ChatRole::Assistant => genai::chat::ChatMessage::assistant(message.content.clone()),
            ChatRole::System => genai::chat::ChatMessage::system(message.content.clone()),
        };

        chat_req = chat_req.append_message(genai_message);
    }

    // Build skills catalog text for the prompt
    let skills_text = match skill_catalog {
        Some(catalog) if !catalog.is_empty() => {
            if use_tools {
                catalog.render_catalog()
            } else {
                catalog.render_all_content()
            }
        }
        _ => String::new(),
    };

    let system_prompt = TemplateEngine::render_system_prompt_with_context(ontology, &skills_text, udfs);
    let system_prompt_len = system_prompt.len();
    let should_summarize_log = !skills_text.is_empty() || system_prompt_len > CHAT_REQUEST_LOG_SUMMARY_THRESHOLD;
    let expected_tool_count = usize::from(use_tools);
    chat_req = chat_req.with_system(system_prompt);

    if should_summarize_log {
        tracing::info!(
            "Generated genai chat request: model={}, messages={}, system_prompt_len={}, use_tools={}, expected_tools={}",
            model,
            chat_req.messages.len(),
            system_prompt_len,
            use_tools,
            expected_tool_count
        );
    } else if let Ok(pretty_json) = serde_json::to_string_pretty(&chat_req) {
        tracing::info!("Generated genai chat request:\n{}", pretty_json);
    } else {
        tracing::info!("Generated genai chat request: {:?}", chat_req);
    }
    chat_req
}

fn generate_answer_chat_request(
    chat_request: &ChatRequest,
    cypher_query: &str,
    cypher_result: &str,
) -> genai::chat::ChatRequest {
    let mut chat_req = genai::chat::ChatRequest::default();
    for (index, message) in chat_request.messages.iter().enumerate() {
        let is_last_user_message = index == chat_request.messages.len() - 1 && message.role == ChatRole::User;

        let genai_message = match message.role {
            ChatRole::User => {
                if is_last_user_message {
                    // Special processing for the last user message
                    let processed_content = process_last_request_prompt(&message.content, cypher_query, cypher_result);
                    genai::chat::ChatMessage::user(processed_content)
                } else {
                    genai::chat::ChatMessage::user(message.content.clone())
                }
            }
            ChatRole::Assistant => genai::chat::ChatMessage::assistant(message.content.clone()),
            ChatRole::System => genai::chat::ChatMessage::system(message.content.clone()),
        };

        chat_req = chat_req.append_message(genai_message);
    }

    // Pretty print the chat request as JSON for logging
    if let Ok(pretty_json) = serde_json::to_string_pretty(&chat_req) {
        tracing::info!("Generated genai chat request:\n{}", pretty_json);
    } else {
        tracing::info!("Generated genai chat request: {:?}", chat_req);
    }
    chat_req
}

fn process_last_request_prompt(
    content: &str,
    cypher_query: &str,
    cypher_result: &str,
) -> String {
    TemplateEngine::render_last_request_prompt(content, cypher_query, cypher_result)
}

#[allow(clippy::pedantic)]
#[derive(OpenApi)]
#[openapi(
    paths(
        text_to_cypher,
        clear_schema_cache,
        clear_udf_cache,
        load_csv_endpoint,
        echo_endpoint,
        list_graphs_endpoint,
        graph_list_endpoint,
        graph_delete_endpoint,
        get_schema_endpoint,
        configured_model_endpoint,
        graph_query_endpoint,
        graph_query_upload_endpoint
    ),
    components(schemas(
        TextToCypherRequest,
        Progress,
        ChatRequest,
        ChatMessage,
        ChatRole,
        ConfiguredModelResponse,
        ErrorResponse,
        GraphQueryRequest,
        GraphListRequest,
        GraphDeleteRequest,
        LoadCsvRequest,
        EchoRequest,
        error::ErrorResponse
    ))
)]
struct ApiDoc;

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    fmt().with_max_level(tracing::Level::INFO).init();

    // Initialize configuration from .env file
    let config = AppConfig::get();
    let rest_port = config.rest_port;
    let mcp_port = config.mcp_port;

    tracing::info!(
        "Starting server with REST API on port {} and MCP on port {}",
        rest_port,
        mcp_port
    );

    // Conditionally start MCP server based on configuration
    let mcp_handle = if config.should_start_mcp_server() {
        Some(tokio::spawn(async move {
            match run_mcp_server(mcp_port, rest_port).await {
                // Only reached on Ctrl-C or SIGTERM: the MCP SDK installs its own handler for
                // them and stops the server. Not a failure, so not a warning. It may not be
                // logged at all: when the HTTP server stops first, this task is aborted below.
                Ok(()) => tracing::info!("MCP server on port {mcp_port} stopped"),
                Err(e) => {
                    tracing::error!(
                        "MCP server on port {mcp_port} failed: {e}. The REST API keeps running without MCP"
                    );
                }
            }
        }))
    } else {
        None
    };

    // Start the HTTP server with Swagger UI at /swagger-ui/
    // OpenAPI documentation will be available at /api-doc/openapi.json
    // Swagger UI will be accessible at:
    // http://localhost:{rest_port}/swagger-ui/

    tracing::info!("Starting HTTP server on 0.0.0.0:{}", rest_port);

    let http_server = HttpServer::new(|| {
        App::new()
            .service(text_to_cypher)
            .service(clear_schema_cache)
            .service(clear_udf_cache)
            .service(load_csv_endpoint)
            .service(echo_endpoint)
            .service(list_graphs_endpoint)
            .service(graph_list_endpoint)
            .service(graph_delete_endpoint)
            .service(get_schema_endpoint)
            .service(configured_model_endpoint)
            .service(graph_query_endpoint)
            .service(graph_query_upload_endpoint)
            .service(SwaggerUi::new("/swagger-ui/{_:.*}").url("/api-doc/openapi.json", ApiDoc::openapi()))
    })
    .bind(("0.0.0.0", rest_port))?
    .run();

    // The REST API is the main service and the process lives as long as it does. MCP is optional
    // (it only starts when DEFAULT_MODEL and DEFAULT_KEY are set), so if it fails, for example
    // because its port is taken, the failure is logged and REST keeps serving.
    if mcp_handle.is_none() {
        tracing::info!("Running HTTP server only");
    }
    let result = http_server.await;
    tracing::info!("HTTP server stopped");
    if let Some(mcp_handle) = mcp_handle {
        mcp_handle.abort();
    }
    result
}

#[derive(Deserialize)]
struct GetSchemaQuery {
    falkordb_connection: Option<String>,
}

async fn discover_graph_schema(
    falkordb_connection: &str,
    graph_name: &str,
) -> Result<Schema, Box<dyn std::error::Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = falkordb_connection
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    // Select the specified graph
    let mut graph = client.select_graph(graph_name);
    let schema = Schema::discover_from_graph(&mut graph, 100)
        .await
        .map_err(|e| format!("Failed to discover schema from graph: {e}"))?;

    // Print the discovered schema
    tracing::info!("Discovered schema: {schema}");
    Ok(schema)
}

fn process_last_user_message(question: &str) -> String {
    TemplateEngine::render_user_prompt(question)
}

#[allow(clippy::cognitive_complexity)]
async fn discover_and_send_schema(
    falkordb_connection: &str,
    graph_name: &str,
    tx: &mpsc::Sender<sse::Event>,
) -> Result<String, ()> {
    try_send!(
        tx,
        Progress::Status(format!("Discovering schema for graph: {graph_name}"))
    );

    let schema = match discover_graph_schema(falkordb_connection, graph_name).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to discover schema: {}", e);
            try_send!(tx, Progress::Error(format!("Failed to discover schema: {e}")));
            return Err(());
        }
    };

    // Serialize and handle errors inline
    let json_schema = match serde_json::to_string(&schema) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to serialize schema to JSON: {}", e);
            try_send!(tx, Progress::Error("Failed to serialize schema".to_string()));
            return Err(());
        }
    };

    tracing::info!("Discovered schema: {}", json_schema);
    Ok(json_schema)
}

async fn send_processing_status(
    request: &TextToCypherRequest,
    service_target: &genai::ServiceTarget,
    tx: &mpsc::Sender<sse::Event>,
) {
    let adapter_kind = service_target.model.adapter_kind;
    let model_name = request.model.as_deref().unwrap_or("unknown");
    send!(
        tx,
        Progress::Status(format!(
            "Processing query for graph: {} using model: {} ({:?})",
            request.graph_name, model_name, adapter_kind
        ))
    );
}

/// Execute a chat request with optional skill tool-calling support.
///
/// If skills are present and the model supports tool calling, registers a `read_skill`
/// tool and handles the tool-call loop. Otherwise falls back to standard chat.
///
/// Returns `Err` with the reason when the chat request fails. It does not send an `Error`
/// event: whether the failure ends the request is the caller's decision.
#[allow(clippy::too_many_arguments)]
async fn execute_chat_with_skills(
    client: &genai::Client,
    model: &str,
    chat_request: &ChatRequest,
    schema: &str,
    skill_catalog: Option<&SkillCatalog>,
    udfs: &str,
    tx: &mpsc::Sender<sse::Event>,
    token_usage: &mut TokenUsage,
) -> Result<String, String> {
    let use_tools = skill_catalog.is_some_and(|c| !c.is_empty()) && skills::supports_tool_calling(model);

    let mut genai_request = generate_create_cypher_query_chat_request_with_skills(
        chat_request,
        schema,
        skill_catalog,
        udfs,
        use_tools,
        model,
    );

    // Register the read_skill tool if supported
    if use_tools && let Some(catalog) = skill_catalog {
        genai_request = genai_request.append_tool(catalog.tool_definition());
    }

    for round in 0..skills::MAX_TOOL_ROUNDS {
        let chat_response = match client.exec_chat(model, genai_request.clone(), None).await {
            Ok(response) => response,
            Err(e) if use_tools => {
                tracing::warn!("Tool-enabled chat request failed; retrying without tools: {}", e);
                send_or_err!(
                    tx,
                    Progress::Status("Tool calling failed; retrying query generation without tools...".to_string())
                );
                let fallback_request = generate_create_cypher_query_chat_request_with_skills(
                    chat_request,
                    schema,
                    skill_catalog,
                    udfs,
                    false,
                    model,
                );
                match client.exec_chat(model, fallback_request, None).await {
                    Ok(response) => {
                        token_usage.add_genai_usage(&response.usage);
                        return Ok(response.into_first_text().unwrap_or_else(|| String::from("NO ANSWER")));
                    }
                    Err(fallback_err) => {
                        return Err(format!("Chat request failed: {e}; fallback failed: {fallback_err}"));
                    }
                }
            }
            Err(e) => return Err(format!("Chat request failed: {e}")),
        };

        token_usage.add_genai_usage(&chat_response.usage);

        let tool_calls = chat_response.tool_calls().into_iter().cloned().collect::<Vec<_>>();

        if tool_calls.is_empty() {
            return Ok(chat_response.into_first_text().unwrap_or_else(|| String::from("NO ANSWER")));
        }

        let tool_call_count = tool_calls.len();

        // Handle tool calls: append assistant turn, then each tool response
        tracing::info!(
            "Round {}/{}: LLM requested {} skill(s)",
            round + 1,
            skills::MAX_TOOL_ROUNDS,
            tool_call_count
        );
        send_or_err!(
            tx,
            Progress::Status(format!("Loading {tool_call_count} skill(s) for query generation..."))
        );

        let tool_responses = skills::resolve_skill_tool_calls(&tool_calls, skill_catalog);
        genai_request = genai_request.append_message(GenAiChatMessage::from(tool_calls));

        for tool_response in tool_responses {
            genai_request = genai_request.append_message(GenAiChatMessage::from(tool_response));
        }
    }

    // Final attempt after exhausting tool rounds
    genai_request.tools = None;
    match client.exec_chat(model, genai_request, None).await {
        Ok(response) => {
            token_usage.add_genai_usage(&response.usage);
            Ok(response.into_first_text().unwrap_or_else(|| String::from("NO ANSWER")))
        }
        Err(e) => Err(format!("Chat request failed after tool rounds: {e}")),
    }
}

async fn execute_chat_stream(
    client: &genai::Client,
    model: &str,
    genai_chat_request: genai::chat::ChatRequest,
    tx: &mpsc::Sender<sse::Event>,
    token_usage: &mut TokenUsage,
) -> String {
    // Enable usage capture so the StreamEnd event carries token counts.
    let options = genai::chat::ChatOptions::default().with_capture_usage(true);

    // Make the actual request to the model
    let chat_response = match client.exec_chat_stream(model, genai_chat_request, Some(&options)).await {
        Ok(response) => response,
        Err(e) => {
            // Report usage accumulated so far before signalling the terminal error,
            // so consumers that treat Error as terminal still receive the usage.
            send_or_empty!(tx, Progress::Usage(*token_usage));
            let error_update = Progress::Error(format!("Chat request failed: {e}"));
            send_or_empty!(tx, error_update);
            return String::new();
        }
    };

    process_chat_stream(chat_response, tx, token_usage).await
}

#[allow(clippy::cognitive_complexity)]
async fn process_chat_stream(
    chat_response: genai::chat::ChatStreamResponse,
    tx: &mpsc::Sender<sse::Event>,
    token_usage: &mut TokenUsage,
) -> String {
    // Number of trailing bytes withheld from live streaming so a trailing
    // `CONFIDENCE: <0-100>` marker is never surfaced to the client mid-stream.
    const HOLD_BYTES: usize = 48;

    let mut full = String::new();
    let mut sent = 0usize;

    // Extract the response stream
    let mut stream = chat_response.stream;
    while let Some(stream_event) = stream.next().await {
        let stream_event = match stream_event {
            Ok(event) => event,
            Err(e) => {
                tracing::error!("Streaming answer failed: {}", e);
                send_or_empty!(tx, Progress::Usage(*token_usage));
                send_or_empty!(tx, Progress::Error(format!("Answer streaming failed: {e}")));
                return String::new();
            }
        };
        match stream_event {
            // A heartbeat only tells that the stream is still alive.
            genai::chat::ChatStreamEvent::Start | genai::chat::ChatStreamEvent::Heartbeat => {}
            genai::chat::ChatStreamEvent::Chunk(chunk) => {
                full.push_str(&chunk.content);
                // Stream everything except the last HOLD_BYTES so the marker,
                // which may be split across chunks, is caught before emission.
                let safe_end = floor_char_boundary(&full, full.len().saturating_sub(HOLD_BYTES));
                if safe_end > sent {
                    send_or_empty!(tx, Progress::ModelOutputChunk(full[sent..safe_end].to_string()));
                    sent = safe_end;
                }
            }
            genai::chat::ChatStreamEvent::ReasoningChunk(_chunk) => {}
            genai::chat::ChatStreamEvent::End(end_event) => {
                if let Some(usage) = end_event.captured_usage.as_ref() {
                    token_usage.add_genai_usage(usage);
                }
            }
            genai::chat::ChatStreamEvent::ThoughtSignatureChunk(_stream_chunk) => {}
            genai::chat::ChatStreamEvent::ToolCallChunk(_tool_chunk) => {}
        }
    }

    let (answer, confidence) = ::text_to_cypher::core::parse_answer_confidence(&full);

    // Flush any remaining clean answer text that was held back during streaming.
    let start = floor_char_boundary(&answer, sent.min(answer.len()));
    if start < answer.len() {
        send_or_empty!(tx, Progress::ModelOutputChunk(answer[start..].to_string()));
    }

    tracing::info!("Final answer: {} (confidence: {:?})", answer, confidence);
    // Emit the aggregated token usage before the terminal Result event so consumers
    // that treat Result as terminal still receive the usage.
    send_or_empty!(tx, Progress::Usage(*token_usage));
    if let Some(confidence) = confidence {
        send_or_empty!(tx, Progress::Confidence(confidence));
    }
    send_or_empty!(tx, Progress::Result(answer.clone()));
    answer
}

/// Returns the largest byte index `<= index` that lies on a UTF-8 char boundary.
fn floor_char_boundary(
    s: &str,
    index: usize,
) -> usize {
    let mut i = index.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_batch(rows: &serde_json::Value) -> (serde_json::Value, usize) {
        let rows = rows.as_array().unwrap().clone();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_snowflake_batch(&rows, |data| async move {
                match data.get("graph_name").and_then(serde_json::Value::as_str) {
                    Some("bad") => Err("boom".to_string()),
                    Some(name) => Ok(serde_json::json!({ "done": name })),
                    None => Err("Missing or invalid 'graph_name' field".to_string()),
                }
            }))
    }

    #[test]
    fn snowflake_batch_answers_every_row_with_its_index() {
        let (body, failed_rows) = run_batch(&serde_json::json!([
            [0, {"graph_name": "a"}],
            [1, {"graph_name": "b"}],
            [7, {"graph_name": "c"}]
        ]));
        assert_eq!(failed_rows, 0);
        assert_eq!(
            body,
            serde_json::json!({"data": [
                [0, {"done": "a"}],
                [1, {"done": "b"}],
                [7, {"done": "c"}]
            ]})
        );
    }

    #[test]
    fn snowflake_batch_reports_failed_rows_without_dropping_others() {
        let (body, failed_rows) = run_batch(&serde_json::json!([
            [0, {"graph_name": "a"}],
            [1, {"graph_name": "bad"}],
            [2, {}],
            [3],
            "not-a-row",
            [5, {"graph_name": "f"}]
        ]));
        assert_eq!(failed_rows, 4);
        assert_eq!(
            body,
            serde_json::json!({"data": [
                [0, {"done": "a"}],
                [1, {"error": "boom"}],
                [2, {"error": "Missing or invalid 'graph_name' field"}],
                [3, {"error": "Data array must have at least 2 elements [index, data]"}],
                [4, {"error": "Each data entry must be an array [index, data]"}],
                [5, {"done": "f"}]
            ]})
        );
    }

    #[test]
    fn snowflake_batch_returns_200_unless_every_row_failed() {
        assert_eq!(snowflake_batch_status(3, 0), StatusCode::OK);
        // Mixed batch: the successful rows may have written, so Snowflake must get their results.
        assert_eq!(snowflake_batch_status(3, 2), StatusCode::OK);
        assert_eq!(snowflake_batch_status(3, 3), StatusCode::BAD_REQUEST);
        // A failed single-row request keeps its previous 400.
        assert_eq!(snowflake_batch_status(1, 1), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn snowflake_row_index_uses_first_cell_or_position() {
        assert_eq!(snowflake_row_index(5, &serde_json::json!([3])), serde_json::json!(3));
        assert_eq!(
            snowflake_row_index(5, &serde_json::json!([1, {}])),
            serde_json::json!(1)
        );
        assert_eq!(snowflake_row_index(5, &serde_json::json!("x")), serde_json::json!(5));
        assert_eq!(snowflake_row_index(5, &serde_json::json!([])), serde_json::json!(5));
    }

    #[test]
    fn required_str_field_rejects_missing_and_empty_values() {
        let data = serde_json::json!({"graph_name": "g", "empty": "", "number": 1});
        assert_eq!(required_str_field(&data, "graph_name", "empty!"), Ok("g".to_string()));
        assert_eq!(required_str_field(&data, "empty", "empty!"), Err("empty!".to_string()));
        assert_eq!(
            required_str_field(&data, "number", "empty!"),
            Err("Missing or invalid 'number' field".to_string())
        );
        assert_eq!(
            required_str_field(&data, "missing", "empty!"),
            Err("Missing or invalid 'missing' field".to_string())
        );
    }

    #[test]
    fn rewrite_csv_uris_only_replaces_the_uri() {
        let query = "LOAD CSV FROM 'file://people.csv' AS row MERGE (p:Person {src: 'people.csv'}) RETURN p";
        assert_eq!(
            rewrite_csv_uris(query, "abc.csv"),
            "LOAD CSV FROM 'file://abc.csv' AS row MERGE (p:Person {src: 'people.csv'}) RETURN p"
        );
    }

    #[test]
    fn rewrite_csv_uris_handles_each_uri_separately() {
        let query = "LOAD CSV FROM 'file://a.csv' AS a LOAD CSV FROM \"file://dir/b.csv\" AS b RETURN a, b";
        assert_eq!(
            rewrite_csv_uris(query, "real.csv"),
            "LOAD CSV FROM 'file://real.csv' AS a LOAD CSV FROM \"file://real.csv\" AS b RETURN a, b"
        );
    }

    #[test]
    fn rewrite_csv_uris_inserts_dollar_signs_literally() {
        let query = "LOAD CSV WITH HEADERS FROM 'file://x.csv' AS row RETURN row";
        assert_eq!(
            rewrite_csv_uris(query, "data_$1_2024.csv"),
            "LOAD CSV WITH HEADERS FROM 'file://data_$1_2024.csv' AS row RETURN row"
        );
    }

    #[test]
    fn rewrite_csv_uris_replaces_the_whole_quoted_path() {
        let cases = [
            (
                "LOAD CSV FROM 'file://people.csv.csv' AS row RETURN row",
                "'file://new.csv'",
            ),
            (
                "LOAD CSV FROM 'file://exports.csv/people.csv' AS row RETURN row",
                "'file://new.csv'",
            ),
            (
                "LOAD CSV FROM 'file://sales data.csv' AS row RETURN row",
                "'file://new.csv'",
            ),
            (
                "LOAD CSV FROM \"file://my dir/q1.csv\" AS row RETURN row",
                "\"file://new.csv\"",
            ),
            (
                "LOAD CSV FROM 'file://it\\'s.csv' AS row RETURN row",
                "'file://new.csv'",
            ),
            (
                "LOAD CSV FROM 'file://EXPORT.CSV' AS row RETURN row",
                "'file://new.csv'",
            ),
        ];
        for (query, uri) in cases {
            assert_eq!(
                rewrite_csv_uris(query, "new.csv"),
                format!("LOAD CSV FROM {uri} AS row RETURN row"),
                "{query}"
            );
        }
    }

    #[test]
    fn rewrite_csv_uris_escapes_quotes_in_the_filename() {
        assert_eq!(
            rewrite_csv_uris("LOAD CSV FROM 'file://a.csv' AS row RETURN row", "x' RETURN 1 //.csv"),
            r"LOAD CSV FROM 'file://x\' RETURN 1 //.csv' AS row RETURN row"
        );
        assert_eq!(
            rewrite_csv_uris(r#"LOAD CSV FROM "file://a.csv" AS row RETURN row"#, r#"a"b\c.csv"#),
            r#"LOAD CSV FROM "file://a\"b\\c.csv" AS row RETURN row"#
        );
    }

    #[test]
    fn rewrite_csv_uris_ignores_uri_text_inside_another_literal() {
        let queries = [
            r#"LOAD CSV FROM 'file://a.csv' AS row RETURN "'file://b.csv'" AS note"#,
            r#"LOAD CSV FROM "file://a.csv" AS row RETURN 'say "file://b.csv"' AS note"#,
            r#"RETURN "it's 'file://b.csv'" AS note"#,
            "MATCH (n:`it's`) RETURN 'file://b.csv' + `x'file://c.csv'` AS v",
            "// it's 'file://b.csv'\nRETURN 1",
            "/* it's\n 'file://b.csv' */ RETURN 1",
            // A backslash before a line break continues the outer literal
            "RETURN \"note \\\n'file://b.csv'\" AS note",
            "RETURN 'note \\\r\n\"file://b.csv\"' AS note",
        ];
        let expected = [
            r#"LOAD CSV FROM 'file://new.csv' AS row RETURN "'file://b.csv'" AS note"#,
            r#"LOAD CSV FROM "file://new.csv" AS row RETURN 'say "file://b.csv"' AS note"#,
            r#"RETURN "it's 'file://b.csv'" AS note"#,
            "MATCH (n:`it's`) RETURN 'file://new.csv' + `x'file://c.csv'` AS v",
            "// it's 'file://b.csv'\nRETURN 1",
            "/* it's\n 'file://b.csv' */ RETURN 1",
            "RETURN \"note \\\n'file://b.csv'\" AS note",
            "RETURN 'note \\\r\n\"file://b.csv\"' AS note",
        ];
        for (query, want) in queries.iter().zip(expected) {
            assert_eq!(rewrite_csv_uris(query, "new.csv"), want, "{query}");
        }
    }

    #[test]
    fn rewrite_csv_uris_escapes_only_the_literals_own_quote() {
        assert_eq!(
            rewrite_csv_uris(
                r#"RETURN "x" AS a LOAD CSV FROM 'file://a.csv' AS row RETURN row"#,
                r#"q"'.csv"#
            ),
            r#"RETURN "x" AS a LOAD CSV FROM 'file://q"\'.csv' AS row RETURN row"#
        );
    }

    #[test]
    fn rewrite_csv_uris_leaves_queries_without_uri_untouched() {
        let query = "MATCH (n) RETURN n.file";
        assert_eq!(rewrite_csv_uris(query, "x.csv"), query);
    }

    #[test]
    fn self_healing_feedback_includes_database_error() {
        let feedback = self_healing_feedback("Query execution failed: Division by zero");
        assert!(feedback.contains("Division by zero"), "{feedback}");
        assert!(!feedback.contains("see logs"), "{feedback}");
    }

    #[test]
    fn validate_and_log_query_returns_errors_instead_of_sending_them() {
        assert_eq!(
            validate_and_log_query("MATCH (n) RETURN n").as_deref(),
            Ok("MATCH (n) RETURN n")
        );
        let errors = validate_and_log_query("MATCH (n) DELETE n").unwrap_err();
        assert!(errors.contains("dangerous"), "{errors}");
    }

    fn insert(
        cache: &SchemaCache,
        connection: &str,
        graph: &str,
        schema: &str,
    ) {
        let generation = cache.generation();
        assert!(cache.insert_if_current(connection, graph, generation, schema.to_string()));
    }

    #[test]
    fn schema_cache_is_isolated_per_connection() {
        let cache = SchemaCache::new(10);
        insert(&cache, "falkor://a:6379", "g", "schema-a");
        insert(&cache, "falkor://b:6379", "g", "schema-b");

        assert_eq!(cache.get("falkor://a:6379", "g").as_deref(), Some("schema-a"));
        assert_eq!(cache.get("falkor://b:6379", "g").as_deref(), Some("schema-b"));
    }

    #[test]
    fn invalidate_graph_clears_every_connection_only_for_that_graph() {
        let cache = SchemaCache::new(10);
        insert(&cache, "falkor://127.0.0.1:6379", "g", "a");
        insert(&cache, "redis://localhost:6379", "g", "b");
        insert(&cache, "falkor://127.0.0.1:6379", "other", "o");

        cache.invalidate_graph("g");

        assert!(cache.get("falkor://127.0.0.1:6379", "g").is_none());
        assert!(cache.get("redis://localhost:6379", "g").is_none());
        assert!(cache.get("falkor://127.0.0.1:6379", "other").is_some());
    }

    #[test]
    fn load_started_before_invalidation_is_not_cached() {
        let cache = SchemaCache::new(10);
        let generation = cache.generation();

        // The graph is deleted while discovery is in flight.
        cache.invalidate_graph("g");

        assert!(!cache.insert_if_current("falkor://a:6379", "g", generation, "stale".to_string()));
        assert!(cache.get("falkor://a:6379", "g").is_none());

        // A load that starts after the invalidation is cached.
        insert(&cache, "falkor://a:6379", "g", "fresh");
        assert_eq!(cache.get("falkor://a:6379", "g").as_deref(), Some("fresh"));
    }

    #[test]
    fn invalidating_one_graph_does_not_discard_loads_of_another() {
        let cache = SchemaCache::new(10);
        let generation = cache.generation();

        cache.invalidate_graph("g");

        assert!(cache.insert_if_current("falkor://a:6379", "other", generation, "o".to_string()));
    }

    #[test]
    fn invalidating_many_graphs_keeps_the_tracked_state_bounded() {
        let cache = SchemaCache::new(10);
        let generation = cache.generation();
        cache.invalidate_graph("g");

        // e.g. `/graph_delete` called with endless unique names of graphs that don't exist.
        for i in 0..10 * MAX_TRACKED_INVALIDATIONS {
            cache.invalidate_graph(&format!("missing-{i}"));
        }
        assert!(cache.lock_invalidations().by_graph.len() <= MAX_TRACKED_INVALIDATIONS);

        // The load of "g" that was in flight when "g" was invalidated is still refused, even
        // though "g" itself is no longer tracked.
        assert!(!cache.insert_if_current("falkor://a:6379", "g", generation, "stale".to_string()));
        insert(&cache, "falkor://a:6379", "g", "fresh");
        assert_eq!(cache.get("falkor://a:6379", "g").as_deref(), Some("fresh"));
    }

    // -- Upload fields are size-limited while they arrive (#22)

    #[allow(clippy::future_not_send)]
    async fn read_first_field_with_limit(
        body: &'static [u8],
        max_bytes: usize,
    ) -> (actix_web::http::StatusCode, String) {
        use actix_web::{App, HttpResponse, test, web};

        #[allow(clippy::future_not_send)]
        async fn handler(
            mut payload: Multipart,
            max_bytes: web::Data<usize>,
        ) -> HttpResponse {
            let mut field = futures_util::stream::StreamExt::next(&mut payload).await.unwrap().unwrap();
            match read_text_field(&mut field, "file", **max_bytes).await {
                Ok(text) => HttpResponse::Ok().body(text),
                Err(error) => error.as_response_error().error_response(),
            }
        }

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(max_bytes))
                .route("/", web::post().to(handler)),
        )
        .await;
        let mut payload = b"--B\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\n".to_vec();
        payload.extend_from_slice(body);
        payload.extend_from_slice(b"\r\n--B--\r\n");
        let request = test::TestRequest::post()
            .uri("/")
            .insert_header(("content-type", "multipart/form-data; boundary=B"))
            .set_payload(payload)
            .to_request();
        let response = test::call_service(&app, request).await;
        let status = response.status();
        let body = test::read_body(response).await;
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[actix_web::test]
    async fn upload_fields_within_the_limit_are_read() {
        assert_eq!(
            read_first_field_with_limit(b"0123456789", 10).await,
            (actix_web::http::StatusCode::OK, "0123456789".to_string())
        );
    }

    #[actix_web::test]
    async fn upload_fields_over_the_limit_are_refused_with_413() {
        let (status, _) = read_first_field_with_limit(b"0123456789X", 10).await;
        assert_eq!(status, actix_web::http::StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[actix_web::test]
    async fn upload_fields_that_are_not_utf8_are_refused_with_400() {
        let (status, body) = read_first_field_with_limit(b"caf\xe9", 10).await;
        assert_eq!(status, actix_web::http::StatusCode::BAD_REQUEST);
        assert!(body.contains("Invalid UTF-8"), "{body}");
    }

    /// Posts `fields` (name, value) to the real `/graph_query_upload` route. Every case here is
    /// refused before the query runs, so no `FalkorDB` is needed.
    #[allow(clippy::future_not_send)]
    async fn upload(fields: &[(&str, &[u8])]) -> (actix_web::http::StatusCode, String) {
        use actix_web::{App, test};

        let app = test::init_service(App::new().service(graph_query_upload_endpoint)).await;
        let mut payload = Vec::new();
        for (name, value) in fields {
            payload.extend_from_slice(
                format!("--B\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
            payload.extend_from_slice(value);
            payload.extend_from_slice(b"\r\n");
        }
        payload.extend_from_slice(b"--B--\r\n");
        let request = test::TestRequest::post()
            .uri("/graph_query_upload/g")
            .insert_header(("content-type", "multipart/form-data; boundary=B"))
            .set_payload(payload)
            .to_request();
        let response = test::call_service(&app, request).await;
        let status = response.status();
        let body = test::read_body(response).await;
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[actix_web::test]
    async fn an_uploaded_query_over_1_mib_is_refused_with_413() {
        let query = vec![b'a'; MAX_UPLOAD_QUERY_BYTES + 1];
        let (status, body) = upload(&[("cypher", &query), ("file", b"a,b")]).await;
        assert_eq!(status, actix_web::http::StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert!(body.contains("'cypher'"), "{body}");
    }

    #[actix_web::test]
    async fn a_repeated_upload_field_is_refused() {
        let (status, body) = upload(&[("file", b"a"), ("file", b"b"), ("cypher", b"RETURN 1")]).await;
        assert_eq!(status, actix_web::http::StatusCode::BAD_REQUEST);
        assert!(body.contains("more than once"), "{body}");
    }

    #[actix_web::test]
    async fn unused_upload_fields_are_skipped() {
        // The extra field is read past, so the missing `file` is what gets reported.
        let (status, body) = upload(&[("extra", b"ignored"), ("cypher", b"RETURN 1")]).await;
        assert_eq!(status, actix_web::http::StatusCode::BAD_REQUEST);
        assert!(body.contains("Missing 'file'"), "{body}");
    }

    // -- The schema cache follows writes (#23)

    #[test]
    fn query_changed_graph_detects_writes_from_falkordb_statistics() {
        let stats = |lines: &[&str]| lines.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(query_changed_graph(&stats(&[
            "Labels added: 1",
            "Nodes created: 1",
            "Query internal execution time: 0.2 milliseconds"
        ])));
        assert!(query_changed_graph(&stats(&["Properties set: 2"])));
        assert!(query_changed_graph(&stats(&["Nodes deleted: 3"])));
        assert!(!query_changed_graph(&stats(&[
            "Cached execution: 1",
            "Query internal execution time: 0.1 milliseconds"
        ])));
        assert!(!query_changed_graph(&stats(&["Nodes created: 0"])));
        assert!(!query_changed_graph(&[]));
    }

    #[test]
    fn cached_schemas_expire() {
        let cache = SchemaCache::with_time_to_live(10, std::time::Duration::from_millis(50));
        insert(&cache, "falkor://a:6379", "g", "schema");
        assert_eq!(cache.get("falkor://a:6379", "g").as_deref(), Some("schema"));
        // Well past the time to live, so a busy test runner can't make this flaky.
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(cache.get("falkor://a:6379", "g"), None);
    }

    // -- Empty environment variables count as unset (#10)

    #[test]
    fn empty_or_blank_values_count_as_unset() {
        assert_eq!(non_empty(None), None);
        assert_eq!(non_empty(Some(String::new())), None);
        assert_eq!(non_empty(Some("   ".to_string())), None);
        assert_eq!(non_empty(Some("sk-key".to_string())).as_deref(), Some("sk-key"));
        assert_eq!(
            non_empty(Some(" openai:gpt-4o \n".to_string())).as_deref(),
            Some("openai:gpt-4o")
        );
    }

    #[test]
    fn blank_paths_count_as_unset_and_others_are_kept_as_given() {
        assert_eq!(non_blank(None), None);
        assert_eq!(non_blank(Some(String::new())), None);
        assert_eq!(non_blank(Some(" \n".to_string())), None);
        assert_eq!(
            non_blank(Some("/data/import ".to_string())).as_deref(),
            Some("/data/import ")
        );
    }

    #[test]
    fn csv_file_names_inside_the_import_folder_are_accepted() {
        for name in ["data.csv", "sub/data.csv", "./data.csv", "my file.csv", "Ünï.csv"] {
            assert!(validate_csv_file_name(name).is_ok(), "{name} should be accepted");
        }
    }

    #[test]
    fn csv_file_names_leaving_the_import_folder_are_rejected() {
        for name in [
            "../data.csv",
            "../../../../etc/passwd",
            "sub/../../data.csv",
            "/etc/passwd",
            "/root/.bashrc",
            "data.csv\0",
            "C:\\outside.csv",
            "c:outside.csv",
            "\\\\server\\share\\outside.csv",
            "sub\\..\\..\\outside.csv",
        ] {
            assert!(validate_csv_file_name(name).is_err(), "{name:?} should be rejected");
        }
    }

    #[test]
    fn rejected_csv_file_names_explain_what_is_accepted() {
        let error = validate_csv_file_name("../../../../etc/passwd").unwrap_err();
        assert!(error.contains("relative path"), "{error}");
    }

    // -- Symlinks in the import folder can't reach outside it

    #[test]
    fn csv_paths_must_resolve_inside_the_import_folder() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("import");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(folder.join("data.csv"), "a\n").unwrap();
        std::fs::write(outside.join("secret.csv"), "s\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, folder.join("external")).unwrap();

        assert!(resolves_inside(&folder, &folder.join("data.csv")));
        assert!(!resolves_inside(&folder, &folder.join("missing.csv")));
        #[cfg(unix)]
        {
            assert!(
                !resolves_inside(&folder, &folder.join("external/secret.csv")),
                "link leaves the folder"
            );
            assert!(!resolves_inside(&folder, &folder.join("external/missing.csv")));
        }
    }
}
