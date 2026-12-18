use crate::chat::{ChatMessage, ChatRequest, ChatRole};
use crate::mcp::tools::TextToCypherTool;
use crate::usage::TokenUsage;
use async_trait::async_trait;
use futures_util::StreamExt;
use rust_mcp_sdk::schema::TextContent;
use rust_mcp_sdk::schema::{
    CallToolRequest, CallToolResult, ListResourcesRequest, ListResourcesResult, ListToolsRequest, ListToolsResult,
    ReadResourceRequest, ReadResourceResult, Resource, RpcError, TextResourceContents, schema_utils::CallToolError,
};
use rust_mcp_sdk::{McpServer, mcp_server::ServerHandler};
use std::fmt::Write;
use std::sync::Arc;

/// Handles MCP messages by forwarding them to this process's REST API.
pub struct MyServerHandler {
    /// Base URL of the REST API, e.g. `http://127.0.0.1:8080`
    rest_base_url: String,
}

impl MyServerHandler {
    /// Creates a handler that forwards to the REST API on `127.0.0.1:{rest_port}`.
    #[must_use]
    pub fn new(rest_port: u16) -> Self {
        Self {
            rest_base_url: format!("http://127.0.0.1:{rest_port}"),
        }
    }
}

#[async_trait]
impl ServerHandler for MyServerHandler {
    async fn handle_list_tools_request(
        &self,
        _request: ListToolsRequest,
        _runtime: Arc<dyn McpServer>,
    ) -> std::result::Result<ListToolsResult, RpcError> {
        tracing::info!("Handling List Tools Request");
        Ok(ListToolsResult {
            meta: None,
            next_cursor: None,
            tools: vec![TextToCypherTool::tool()],
        })
    }

    async fn handle_list_resources_request(
        &self,
        _request: ListResourcesRequest,
        _runtime: Arc<dyn McpServer>,
    ) -> std::result::Result<ListResourcesResult, RpcError> {
        tracing::info!("Handling List Resources Request");

        match get_falkordb_graphs(&self.rest_base_url).await {
            Ok(graphs) => {
                let resources: Vec<Resource> = graphs
                    .into_iter()
                    .map(|graph_name| Resource {
                        uri: graph_resource_uri(&graph_name),
                        name: format!("Graph: {graph_name}"),
                        description: Some(format!("FalkorDB graph database: {graph_name}")),
                        mime_type: Some("application/json".to_string()),
                        annotations: None,
                        meta: None,
                        size: None,
                        title: None,
                    })
                    .collect();

                Ok(ListResourcesResult {
                    meta: None,
                    next_cursor: None,
                    resources,
                })
            }
            Err(e) => {
                tracing::error!("Failed to list FalkorDB graphs: {}", e);
                Err(RpcError::internal_error())
            }
        }
    }

    async fn handle_read_resource_request(
        &self,
        request: ReadResourceRequest,
        _runtime: Arc<dyn McpServer>,
    ) -> std::result::Result<ReadResourceResult, RpcError> {
        tracing::info!("Handling Read Resource Request for URI: {}", request.params.uri);

        // Parse the URI to extract graph name
        if let Some(graph_name) = graph_name_from_resource_uri(&request.params.uri) {
            match get_graph_schema_via_api(&self.rest_base_url, &graph_name).await {
                Ok(schema_info) => {
                    let text_content = TextResourceContents {
                        uri: request.params.uri,
                        mime_type: Some("application/json".to_string()),
                        text: schema_info,
                        meta: None,
                    };
                    Ok(ReadResourceResult {
                        meta: None,
                        contents: vec![text_content.into()],
                    })
                }
                Err(e) => {
                    tracing::error!("Failed to read graph schema for {}: {}", graph_name, e);
                    Err(RpcError::invalid_params())
                }
            }
        } else {
            Err(RpcError::invalid_params())
        }
    }

    async fn handle_call_tool_request(
        &self,
        request: CallToolRequest,
        _runtime: Arc<dyn McpServer>,
    ) -> std::result::Result<CallToolResult, CallToolError> {
        tracing::info!("Handling Call Tool Request");
        if request.tool_name() == TextToCypherTool::tool_name() {
            // Get the arguments from the request
            let arguments = request.params.arguments.unwrap_or_default();
            let arguments_value = serde_json::Value::Object(arguments);

            // Parse the tool arguments
            match serde_json::from_value::<TextToCypherTool>(arguments_value.clone()) {
                Ok(tool_args) => {
                    tracing::info!("TextToCypherTool called with arguments:");
                    tracing::info!("  graph_name: {}", tool_args.graph_name);
                    tracing::info!("  question: {}", tool_args.question);

                    // Forward the request to the HTTP endpoint
                    match forward_to_http_endpoint(&self.rest_base_url, tool_args).await {
                        Ok(result) => Ok(CallToolResult::text_content(vec![TextContent::from(result)])),
                        Err(e) => {
                            tracing::error!("Failed to forward request to HTTP endpoint: {}", e);
                            Err(CallToolError::new(std::io::Error::other(format!(
                                "HTTP forwarding failed: {e}"
                            ))))
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to parse TextToCypherTool arguments: {}", e);
                    Err(CallToolError::new(e))
                }
            }
        } else {
            Err(CallToolError::unknown_tool(request.tool_name().to_string()))
        }
    }

    async fn on_initialized(
        &self,
        _runtime: Arc<dyn McpServer>,
    ) {
    }
}

// Helper function to forward MCP tool request to HTTP endpoint
async fn forward_to_http_endpoint(
    rest_base_url: &str,
    tool_args: TextToCypherTool,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let http_request = create_http_request_payload(tool_args);
    let response = send_http_request(rest_base_url, &http_request).await?;
    process_sse_response(response).await
}

// Create HTTP request payload for the text-to-cypher endpoint
fn create_http_request_payload(tool_args: TextToCypherTool) -> serde_json::Value {
    let chat_request = ChatRequest {
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: tool_args.question,
        }],
    };

    serde_json::json!({
        "graph_name": tool_args.graph_name,
        "chat_request": chat_request,
        "model": null,
        "key": null
    })
}

// Send HTTP request to the text-to-cypher endpoint
async fn send_http_request(
    rest_base_url: &str,
    http_request: &serde_json::Value,
) -> Result<reqwest::Response, Box<dyn std::error::Error + Send + Sync>> {
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{rest_base_url}/text_to_cypher"))
        .header("Content-Type", "application/json")
        .json(http_request)
        .send()
        .await?;

    if !response.status().is_success() {
        return Err(format!("HTTP request failed with status: {}", response.status()).into());
    }

    Ok(response)
}

// Process SSE response stream from the HTTP endpoint
async fn process_sse_response(response: reqwest::Response) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut stream = response.bytes_stream();
    let mut result_buffer = String::new();
    let mut final_result = String::new();
    let mut token_usage: Option<TokenUsage> = None;
    let mut confidence: Option<u8> = None;

    let mut lines = SseDataLines::default();

    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result?;
        for data in lines.push(&chunk) {
            process_sse_event(
                &data,
                &mut result_buffer,
                &mut final_result,
                &mut token_usage,
                &mut confidence,
            )?;
        }
    }
    if let Some(data) = lines.finish() {
        process_sse_event(
            &data,
            &mut result_buffer,
            &mut final_result,
            &mut token_usage,
            &mut confidence,
        )?;
    }

    Ok(build_complete_response(
        &result_buffer,
        &final_result,
        token_usage.as_ref(),
        confidence,
    ))
}

/// Splits an SSE byte stream into `data:` payloads.
///
/// Network chunks do not respect line boundaries, so an event (or a multi-byte UTF-8
/// character) can be split across chunks. Bytes after the last newline are kept until the
/// rest of the line arrives. Each byte is scanned for a newline once, so a large event that
/// arrives in many chunks is processed in linear time.
#[derive(Default)]
struct SseDataLines {
    pending: Vec<u8>,
}

impl SseDataLines {
    /// Adds a chunk and returns the payloads of every `data:` line it completed.
    fn push(
        &mut self,
        chunk: &[u8],
    ) -> Vec<String> {
        let mut payloads = Vec::new();
        let mut rest = chunk;
        // Only the new chunk is searched: `pending` never contains a newline.
        while let Some(newline) = rest.iter().position(|&b| b == b'\n') {
            let (line, tail) = rest.split_at(newline + 1);
            if self.pending.is_empty() {
                payloads.extend(Self::data_payload(line));
            } else {
                self.pending.extend_from_slice(line);
                payloads.extend(Self::data_payload(&self.pending));
                self.pending.clear();
            }
            rest = tail;
        }
        self.pending.extend_from_slice(rest);
        payloads
    }

    /// Returns the payload of a final `data:` line that was not newline-terminated.
    fn finish(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.pending);
        Self::data_payload(&line)
    }

    fn data_payload(line: &[u8]) -> Option<String> {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches(['\n', '\r']);
        line.strip_prefix("data:")
            .map(|data| data.strip_prefix(' ').unwrap_or(data).to_string())
    }
}

// Process individual SSE event
fn process_sse_event(
    data: &str,
    result_buffer: &mut String,
    final_result: &mut String,
    token_usage: &mut Option<TokenUsage>,
    confidence: &mut Option<u8>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Ok(progress) = serde_json::from_str::<serde_json::Value>(data)
        && let Some(event_type) = progress.as_object().and_then(|obj| obj.keys().next())
    {
        match event_type.as_str() {
            "Status" => handle_status_event(&progress, result_buffer),
            "Schema" => handle_schema_event(result_buffer),
            "CypherQuery" => handle_cypher_query_event(&progress, result_buffer),
            "CypherResult" => handle_cypher_result_event(&progress, result_buffer),
            "ModelOutputChunk" => handle_model_output_chunk(&progress, final_result),
            "Result" => handle_result_event(&progress, final_result),
            "Confidence" => handle_confidence_event(&progress, confidence),
            "Usage" => handle_usage_event(&progress, token_usage),
            "Error" => return handle_error_event(&progress),
            _ => tracing::debug!("Unknown event type: {}", event_type),
        }
    }
    Ok(())
}

// Handle different types of SSE events
fn handle_status_event(
    progress: &serde_json::Value,
    result_buffer: &mut String,
) {
    if let Some(status) = progress.get("Status").and_then(|v| v.as_str()) {
        tracing::info!("Status: {}", status);
        writeln!(result_buffer, "Status: {status}").unwrap();
    }
}

fn handle_schema_event(result_buffer: &mut String) {
    tracing::info!("Schema discovered");
    result_buffer.push_str("Schema: Discovered\n");
}

fn handle_cypher_query_event(
    progress: &serde_json::Value,
    result_buffer: &mut String,
) {
    if let Some(query) = progress.get("CypherQuery").and_then(|v| v.as_str()) {
        tracing::info!("Generated Cypher: {}", query);
        writeln!(result_buffer, "Cypher Query: {query}").unwrap();
    }
}

fn handle_cypher_result_event(
    progress: &serde_json::Value,
    result_buffer: &mut String,
) {
    if let Some(cypher_result) = progress.get("CypherResult").and_then(|v| v.as_str()) {
        tracing::info!("Cypher result: {}", cypher_result);
        writeln!(result_buffer, "Query Result: {cypher_result}").unwrap();
    }
}

fn handle_model_output_chunk(
    progress: &serde_json::Value,
    final_result: &mut String,
) {
    if let Some(chunk) = progress.get("ModelOutputChunk").and_then(|v| v.as_str()) {
        final_result.push_str(chunk);
    }
}

fn handle_result_event(
    progress: &serde_json::Value,
    final_result: &mut String,
) {
    if let Some(result) = progress.get("Result").and_then(|v| v.as_str()) {
        tracing::info!("Final result received");
        *final_result = result.to_string();
    }
}

fn handle_confidence_event(
    progress: &serde_json::Value,
    confidence: &mut Option<u8>,
) {
    if let Some(value) = progress.get("Confidence").and_then(serde_json::Value::as_u64) {
        let value = u8::try_from(value.min(100)).unwrap_or(100);
        tracing::info!("Answer confidence: {}", value);
        *confidence = Some(value);
    }
}

fn handle_error_event(progress: &serde_json::Value) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(error) = progress.get("Error").and_then(|v| v.as_str()) {
        tracing::error!("Error from HTTP endpoint: {}", error);
        return Err(format!("Error from text-to-cypher service: {error}").into());
    }
    Ok(())
}

fn handle_usage_event(
    progress: &serde_json::Value,
    token_usage: &mut Option<TokenUsage>,
) {
    if let Some(usage) = progress
        .get("Usage")
        .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok())
    {
        tracing::info!(
            "Token usage: prompt={}, completion={}, total={}",
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens
        );
        *token_usage = Some(usage);
    }
}

// Build the complete response from buffer and final result
fn build_complete_response(
    result_buffer: &str,
    final_result: &str,
    token_usage: Option<&TokenUsage>,
    confidence: Option<u8>,
) -> String {
    let mut response = if final_result.is_empty() {
        result_buffer.trim().to_string()
    } else {
        format!("{}\n\nFinal Answer:\n{}", result_buffer.trim(), final_result)
    };

    if let Some(confidence) = confidence {
        write!(response, "\n\nConfidence: {confidence}%").unwrap();
    }

    if let Some(usage) = token_usage {
        write!(
            response,
            "\n\nToken Usage: prompt={}, completion={}, total={}",
            usage.prompt_tokens, usage.completion_tokens, usage.total_tokens
        )
        .unwrap();
    }

    response
}

// Helper function to get list of graphs from FalkorDB via REST API
async fn get_falkordb_graphs(rest_base_url: &str) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    // Call the local REST API endpoint
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{rest_base_url}/list_graphs"))
        .send()
        .await
        .map_err(|e| format!("Failed to call list_graphs API: {e}"))?;

    if response.status().is_success() {
        let graphs: Vec<String> = response.json().await.map_err(|e| format!("Failed to parse response: {e}"))?;
        Ok(graphs)
    } else {
        Err(format!("API returned error status: {}", response.status()).into())
    }
}

const GRAPH_RESOURCE_PREFIX: &str = "falkordb://graph/";

/// The MCP resource URI of a graph. The name is percent-encoded so names containing `/`, `?`,
/// `#`, `%` or spaces still form one valid URI that maps back to the same graph.
fn graph_resource_uri(graph_name: &str) -> String {
    let mut uri = String::from(GRAPH_RESOURCE_PREFIX);
    for byte in graph_name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    uri
}

/// The graph name in a `falkordb://graph/{name}` resource URI, percent-decoded. URIs written
/// by hand with a plain name still work, since a name without `%` decodes to itself.
fn graph_name_from_resource_uri(uri: &str) -> Option<String> {
    let encoded = uri.strip_prefix(GRAPH_RESOURCE_PREFIX)?.as_bytes();
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < encoded.len() {
        let hex_byte = (encoded[i] == b'%')
            .then(|| encoded.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(byte) = hex_byte {
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(encoded[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The REST `/get_schema/{graph_name}` URL, with the graph name encoded as one path segment
/// so `?`, `#` and `/` in it can't turn into a query string, a fragment or another path.
///
/// Graphs named `.` or `..` can't be addressed this way: URLs treat those segments (even
/// percent-encoded) as "this folder" and "parent folder", so they are refused with an error
/// instead of silently asking for a different URL.
fn get_schema_url(
    rest_base_url: &str,
    graph_name: &str,
) -> Result<reqwest::Url, Box<dyn std::error::Error + Send + Sync>> {
    if matches!(graph_name, "." | "..") {
        return Err(format!("The schema of a graph named '{graph_name}' can't be read through a URL").into());
    }
    let mut url = reqwest::Url::parse(rest_base_url).map_err(|e| format!("Invalid REST base URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|()| format!("Invalid REST base URL: {rest_base_url}"))?
        .pop_if_empty()
        .extend(["get_schema", graph_name]);
    Ok(url)
}

// Helper function to get schema information for a specific graph via REST API
async fn get_graph_schema_via_api(
    rest_base_url: &str,
    graph_name: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Call the local REST API endpoint
    let client = reqwest::Client::new();
    let response = client
        .get(get_schema_url(rest_base_url, graph_name)?)
        .send()
        .await
        .map_err(|e| format!("Failed to call get_schema API: {e}"))?;

    if response.status().is_success() {
        let schema: String = response.json().await.map_err(|e| format!("Failed to parse response: {e}"))?;
        Ok(schema)
    } else {
        Err(format!("API returned error status: {}", response.status()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Feeds the SSE events a real run emits and returns the assembled MCP response.
    fn assemble(events: &[&str]) -> String {
        let mut result_buffer = String::new();
        let mut final_result = String::new();
        let mut token_usage: Option<TokenUsage> = None;
        let mut confidence: Option<u8> = None;
        for data in events {
            process_sse_event(
                data,
                &mut result_buffer,
                &mut final_result,
                &mut token_usage,
                &mut confidence,
            )
            .unwrap();
        }
        build_complete_response(&result_buffer, &final_result, token_usage.as_ref(), confidence)
    }

    #[test]
    fn handler_targets_the_configured_rest_port() {
        assert_eq!(MyServerHandler::new(8081).rest_base_url, "http://127.0.0.1:8081");
        assert_eq!(MyServerHandler::new(8080).rest_base_url, "http://127.0.0.1:8080");
    }

    #[test]
    fn sse_event_split_across_chunks_is_reassembled() {
        let event = format!("data: {{\"Result\":\"{}\"}}\n\n", "x".repeat(20_000));
        let (first, second) = event.as_bytes().split_at(event.len() / 2);

        let mut lines = SseDataLines::default();
        assert!(lines.push(first).is_empty(), "no complete line yet");
        let payloads = lines.push(second);

        assert_eq!(payloads.len(), 1);
        let response = assemble(&[payloads[0].as_str()]);
        assert!(response.contains(&"x".repeat(20_000)));
    }

    #[test]
    fn large_event_in_many_small_chunks_is_reassembled() {
        let event = format!(
            "data: {{\"Status\":\"a\"}}\n\ndata: {{\"Result\":\"{}\"}}\n\ndata: {{\"Status\":\"b\"}}\n",
            "y".repeat(100_000)
        );

        let mut lines = SseDataLines::default();
        let mut payloads = Vec::new();
        for chunk in event.as_bytes().chunks(7) {
            payloads.extend(lines.push(chunk));
        }

        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[0], r#"{"Status":"a"}"#);
        assert_eq!(payloads[1], format!(r#"{{"Result":"{}"}}"#, "y".repeat(100_000)));
        assert_eq!(payloads[2], r#"{"Status":"b"}"#);
        assert!(lines.finish().is_none());
    }

    #[test]
    fn multibyte_character_split_across_chunks_is_preserved() {
        let event = "data: {\"Result\":\"café ✓\"}\n".as_bytes();
        // Split inside the 3-byte encoding of the check mark
        let split = event.iter().position(|&b| b == 0xE2).unwrap() + 1;

        let mut lines = SseDataLines::default();
        let pushed = lines.push(&event[..split]);
        assert!(pushed.is_empty(), "{pushed:?}");
        assert_eq!(lines.push(&event[split..]), vec![r#"{"Result":"café ✓"}"#.to_string()]);
    }

    #[test]
    fn several_events_in_one_chunk_and_trailing_line_without_newline() {
        let mut lines = SseDataLines::default();
        let payloads =
            lines.push(b"data: {\"Status\":\"a\"}\n\ndata: {\"Status\":\"b\"}\r\n\ndata: {\"Result\":\"c\"}");
        assert_eq!(payloads, vec![r#"{"Status":"a"}"#, r#"{"Status":"b"}"#]);
        assert_eq!(lines.finish().as_deref(), Some(r#"{"Result":"c"}"#));
    }

    #[test]
    fn confidence_event_is_surfaced_in_mcp_response() {
        let response = assemble(&[r#"{"Result":"The city names are A, B, C, and D."}"#, r#"{"Confidence":100}"#]);
        assert!(response.contains("Final Answer:\nThe city names are A, B, C, and D."));
        assert!(response.contains("Confidence: 100%"));
    }

    #[test]
    fn confidence_is_omitted_when_absent_and_clamped_when_high() {
        let without = assemble(&[r#"{"Result":"An answer."}"#]);
        assert!(!without.contains("Confidence:"));

        let clamped = assemble(&[r#"{"Result":"An answer."}"#, r#"{"Confidence":250}"#]);
        assert!(clamped.contains("Confidence: 100%"));
    }

    // -- Graph names are encoded in resource URIs and REST URLs (#3)

    #[test]
    fn graph_resource_uris_round_trip_any_graph_name() {
        for name in ["sales", "sales?x", "a#b", "a/b", "my graph", "100%", "Ünï", "x%3Fy"] {
            let uri = graph_resource_uri(name);
            assert!(
                !uri[GRAPH_RESOURCE_PREFIX.len()..].contains(['?', '#', '/', ' ']),
                "{uri}"
            );
            assert_eq!(graph_name_from_resource_uri(&uri).as_deref(), Some(name), "{uri}");
        }
        assert_eq!(graph_resource_uri("sales"), "falkordb://graph/sales");
        assert_eq!(graph_resource_uri("sales?x"), "falkordb://graph/sales%3Fx");
    }

    #[test]
    fn hand_written_resource_uris_still_work() {
        assert_eq!(
            graph_name_from_resource_uri("falkordb://graph/sales").as_deref(),
            Some("sales")
        );
        assert_eq!(
            graph_name_from_resource_uri("falkordb://graph/50%").as_deref(),
            Some("50%")
        );
        assert_eq!(graph_name_from_resource_uri("other://graph/sales"), None);
    }

    #[test]
    fn get_schema_url_keeps_the_graph_name_in_one_path_segment() {
        let url = |name| get_schema_url("http://127.0.0.1:8080", name).unwrap().to_string();
        assert_eq!(url("sales"), "http://127.0.0.1:8080/get_schema/sales");
        assert_eq!(url("sales?x"), "http://127.0.0.1:8080/get_schema/sales%3Fx");
        assert_eq!(url("a#b"), "http://127.0.0.1:8080/get_schema/a%23b");
        assert_eq!(url("a/b"), "http://127.0.0.1:8080/get_schema/a%2Fb");
        assert_eq!(
            get_schema_url("http://127.0.0.1:8080/", "g").unwrap().to_string(),
            "http://127.0.0.1:8080/get_schema/g"
        );
    }

    #[test]
    fn get_schema_url_refuses_dot_segments() {
        for name in [".", ".."] {
            let error = get_schema_url("http://127.0.0.1:8080", name).unwrap_err().to_string();
            assert!(error.contains(&format!("'{name}'")), "{error}");
        }
        // Dots inside a longer name are ordinary characters.
        assert_eq!(
            get_schema_url("http://127.0.0.1:8080", "...").unwrap().to_string(),
            "http://127.0.0.1:8080/get_schema/..."
        );
    }
}
