//! Core text-to-cypher pipeline logic
//!
//! This module contains the shared logic for text-to-cypher conversion that works
//! in both the standalone HTTP server and library contexts.

use crate::chat::{ChatRequest, ChatRole};
use crate::formatter::{build_falkordb_async_client, format_query_records, rows_lossy};
use crate::schema::discovery::Schema;
use crate::skills::{self, SkillCatalog};
use crate::template::TemplateEngine;
use crate::udf::{UdfCatalog, UdfError};
use crate::usage::TokenUsage;
use crate::validator::CypherValidator;
use falkordb::{FalkorAsyncClient, FalkorConnectionInfo};
use genai::adapter::AdapterKind;
use genai::chat::ChatMessage as GenAiChatMessage;
use genai::resolver::{AuthData, AuthResolver, Endpoint, ServiceTargetResolver};
use genai::{Client as GenAiClient, ModelIden};
use regex::Regex;
use std::borrow::Cow;
use std::error::Error;
use std::sync::OnceLock;

/// Matches a trailing `CONFIDENCE: <0-100>` marker emitted by the answer prompt.
fn confidence_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)\s*CONFIDENCE:\s*(\d{1,3})\s*\.?\s*$").expect("valid confidence regex"))
}

/// Extracts a trailing `CONFIDENCE: <0-100>` marker from an answer.
///
/// Returns the answer with the marker removed (trimmed at the end) and the
/// parsed confidence value clamped to `0..=100`, or `None` if no marker is present.
#[must_use]
pub fn parse_answer_confidence(answer: &str) -> (String, Option<u8>) {
    confidence_regex().captures(answer).map_or_else(
        || (answer.trim_end().to_string(), None),
        |caps| {
            let whole = caps.get(0).map_or(0, |m| m.start());
            let confidence = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<u16>().ok())
                .map(|v| u8::try_from(v.min(100)).unwrap_or(100));
            (answer[..whole].trim_end().to_string(), confidence)
        },
    )
}

/// Discovers the graph schema and returns it as a JSON string
///
/// # Errors
///
/// Returns an error if connection fails, schema discovery fails, or JSON serialization fails
pub async fn discover_graph_schema(
    falkordb_connection: &str,
    graph_name: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = falkordb_connection
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let mut graph = client.select_graph(graph_name);
    let schema = Schema::discover_from_graph(&mut graph, 100)
        .await
        .map_err(|e| format!("Failed to discover schema: {e}"))?;

    let json_schema = serde_json::to_string(&schema).map_err(|e| format!("Failed to serialize schema: {e}"))?;

    Ok(json_schema)
}

/// Discovers the user-defined functions (UDFs) loaded on a `FalkorDB` instance.
///
/// UDFs are instance-global, so the returned catalog reflects every library on the connected
/// server regardless of graph.
///
/// # Errors
///
/// Returns [`UdfError::Unsupported`] when the server does not support the `GRAPH.UDF` command
/// (older `FalkorDB`), and [`UdfError::Transport`] when the connection cannot be established or the
/// command fails for another reason.
pub async fn discover_udfs(falkordb_connection: &str) -> Result<UdfCatalog, UdfError> {
    let connection_info: FalkorConnectionInfo = falkordb_connection
        .try_into()
        .map_err(|e| UdfError::Transport(format!("Invalid connection info: {e}")))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| UdfError::Transport(format!("Failed to build client: {e}")))?;

    UdfCatalog::discover(&client).await
}

/// Generates a Cypher query from natural language using AI
///
/// # Errors
///
/// Returns an error if AI chat request fails, validation fails, or no query is generated
pub async fn generate_cypher_query(
    chat_request: &ChatRequest,
    schema: &str,
    client: &GenAiClient,
    model: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    generate_cypher_query_with_skills(chat_request, schema, client, model, None).await
}

/// Generates a Cypher query with optional dynamic skill loading via tool calling.
///
/// When skills are provided and the model supports tool calling, the LLM can
/// request full skill content on-demand via the `read_skill` tool. For providers
/// without tool support, skill content is injected directly into the prompt.
///
/// # Errors
///
/// Returns an error if AI chat request fails, validation fails, or no query is generated
pub async fn generate_cypher_query_with_skills(
    chat_request: &ChatRequest,
    schema: &str,
    client: &GenAiClient,
    model: &str,
    skill_catalog: Option<&SkillCatalog>,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut usage = TokenUsage::new();
    generate_cypher_query_with_skills_and_usage(chat_request, schema, client, model, skill_catalog, &mut usage).await
}

/// Generates a Cypher query (with optional skills), accumulating token usage.
///
/// Behaves like [`generate_cypher_query_with_skills`] but also records the
/// [`TokenUsage`] summed across every LLM call made while producing the query
/// (tool-call rounds, fallback, and the final forced response) into `token_usage`.
///
/// Usage is accumulated as calls are made, so the counts captured in `token_usage`
/// remain valid even when this function returns an error (e.g. validation failure).
///
/// # Errors
///
/// Returns an error if AI chat request fails, validation fails, or no query is generated
pub async fn generate_cypher_query_with_skills_and_usage(
    chat_request: &ChatRequest,
    schema: &str,
    client: &GenAiClient,
    model: &str,
    skill_catalog: Option<&SkillCatalog>,
    token_usage: &mut TokenUsage,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    generate_cypher_query_with_context_and_usage(chat_request, schema, client, model, skill_catalog, "", token_usage)
        .await
}

/// Generates a Cypher query with optional skills and optional UDF context, accumulating token usage.
///
/// Like [`generate_cypher_query_with_skills_and_usage`], but also injects the rendered `udfs`
/// block (see [`crate::udf::UdfCatalog::render`]) into the system prompt so the model can call
/// instance user-defined functions. Pass an empty `udfs` string for no UDF context.
///
/// # Errors
///
/// Returns an error if AI chat request fails, validation fails, or no query is generated
pub async fn generate_cypher_query_with_context_and_usage(
    chat_request: &ChatRequest,
    schema: &str,
    client: &GenAiClient,
    model: &str,
    skill_catalog: Option<&SkillCatalog>,
    udfs: &str,
    token_usage: &mut TokenUsage,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    // Library callers may pass `provider:model`; genai only reads `provider::model`.
    let model = &normalize_model_name(model);
    let use_tools = skill_catalog.is_some_and(|c| !c.is_empty()) && skills::supports_tool_calling(model);

    let mut genai_chat_request =
        create_cypher_query_chat_request_with_skills(chat_request, schema, skill_catalog, udfs, use_tools);

    // Register the read_skill tool if supported
    if use_tools && let Some(catalog) = skill_catalog {
        genai_chat_request = genai_chat_request.append_tool(catalog.tool_definition());
    }

    for _round in 0..skills::MAX_TOOL_ROUNDS {
        let chat_response = match client.exec_chat(model, genai_chat_request.clone(), None).await {
            Ok(response) => response,
            Err(err) if use_tools => {
                tracing::warn!("Tool-enabled chat request failed; retrying without tools: {err}");
                let fallback_request =
                    create_cypher_query_chat_request_with_skills(chat_request, schema, skill_catalog, udfs, false);
                let fallback_response = client
                    .exec_chat(model, fallback_request, None)
                    .await
                    .map_err(|fallback_err| format!("Chat request failed: {err}; fallback failed: {fallback_err}"))?;
                token_usage.add_genai_usage(&fallback_response.usage);
                let query = fallback_response.into_first_text().unwrap_or_else(|| "NO ANSWER".to_string());
                return validate_generated_query(&query);
            }
            Err(err) => return Err(format!("Chat request failed: {err}").into()),
        };

        token_usage.add_genai_usage(&chat_response.usage);

        let tool_calls = chat_response.tool_calls().into_iter().cloned().collect::<Vec<_>>();

        if tool_calls.is_empty() {
            // No tool calls — extract query from text response
            let query = chat_response.into_first_text().unwrap_or_else(|| "NO ANSWER".to_string());
            return validate_generated_query(&query);
        }

        // Handle tool calls: append assistant turn once, then each tool response
        tracing::info!("LLM requested {} skill(s)", tool_calls.len());
        genai_chat_request = genai_chat_request.append_message(GenAiChatMessage::from(tool_calls.clone()));

        for tool_response in skills::resolve_skill_tool_calls(&tool_calls, skill_catalog) {
            genai_chat_request = genai_chat_request.append_message(GenAiChatMessage::from(tool_response));
        }
    }

    // If we exhausted tool rounds, force one final text response without allowing another tool call.
    genai_chat_request.tools = None;
    let final_response = client
        .exec_chat(model, genai_chat_request, None)
        .await
        .map_err(|e| format!("Chat request failed after tool rounds: {e}"))?;

    token_usage.add_genai_usage(&final_response.usage);
    let query = final_response.into_first_text().unwrap_or_else(|| "NO ANSWER".to_string());
    validate_generated_query(&query)
}

/// Validate and clean a generated query string.
fn validate_generated_query(query: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
    if query.trim().is_empty() || query.trim() == "NO ANSWER" {
        return Err("No valid query was generated".into());
    }

    let clean_query = clean_generated_cypher_response(query);

    let validation_result = CypherValidator::validate(&clean_query);
    if !validation_result.is_valid {
        return Err(format!("Query validation failed: {}", validation_result.errors.join("; ")).into());
    }

    Ok(clean_query)
}

/// Clean common formatting that LLMs may add around generated Cypher.
#[must_use]
pub fn clean_generated_cypher_response(response: &str) -> String {
    let mut query = extract_fenced_block(response).unwrap_or(response).trim();

    query = strip_known_prefixes(query);
    query = strip_surrounding_quotes(query);
    // Before the header check, so `/* note */ x=1 MATCH ...` still gets its `CYPHER` prefix.
    query = skip_leading_comments(query);

    let normalized = normalize_parameter_header(query);
    let mut query = normalized.as_ref();

    query = trim_to_first_cypher_keyword(query);
    query = strip_explanation_suffix(query);
    query = strip_surrounding_quotes(query);

    flatten_to_single_line(query).replace("```", "").trim().to_string()
}

/// What a byte of a Cypher query belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    /// Executable Cypher.
    Code,
    /// A string literal or a backtick-quoted name, quotes included.
    Literal,
    /// A `// ...` comment, up to (not including) the line break.
    LineComment,
    /// A `/* ... */` comment, delimiters included.
    BlockComment,
}

/// Labels every byte of `query` with the [`Region`] it belongs to.
fn regions(query: &str) -> Vec<Region> {
    let bytes = query.as_bytes();
    let mut out = vec![Region::Code; bytes.len()];
    let mut i = 0;
    while i < bytes.len() {
        let (region, end) = match bytes[i] {
            quote @ (b'\'' | b'"' | b'`') => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != quote {
                    j += if bytes[j] == b'\\' && quote != b'`' { 2 } else { 1 };
                }
                (Region::Literal, (j + 1).min(bytes.len()))
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => (
                Region::LineComment,
                query[i..].find('\n').map_or(bytes.len(), |offset| i + offset),
            ),
            b'/' if bytes.get(i + 1) == Some(&b'*') => (
                Region::BlockComment,
                query[i + 2..].find("*/").map_or(bytes.len(), |offset| i + 2 + offset + 2),
            ),
            _ => {
                i += 1;
                continue;
            }
        };
        out[i..end].fill(region);
        i = end;
    }
    out
}

/// Joins a multi-line query into one line without changing what it does.
///
/// Line breaks in code and block comments become spaces. `//` comments are dropped:
/// once the lines are joined, a comment at the end of one line would otherwise turn every
/// following line into comment text. String literals, line breaks included, are kept as is.
fn flatten_to_single_line(query: &str) -> String {
    let regions = regions(query);
    let mut out = String::with_capacity(query.len());
    for (index, c) in query.char_indices() {
        match regions[index] {
            Region::LineComment => {}
            Region::Code | Region::BlockComment if c.is_whitespace() => {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            Region::Literal | Region::Code | Region::BlockComment => out.push(c),
        }
    }
    out
}

/// Matches a leading `FalkorDB` parameter header: an optional `CYPHER` keyword followed by
/// one or more `name=value` pairs (possibly comma-separated) before the first query clause.
fn param_header_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?is)^\s*(?:cypher\s+)?((?:[a-z_][a-z0-9_]*\s*=\s*(?:'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|\[[^\]]*\]|\{[^}]*\}|\([^)]*\)|[^\s,]+)\s*,?\s*)+)(match|optional|call|return|with|unwind|create|merge|load\s+csv)\b"#,
        )
        .expect("valid param header regex")
    })
}

/// Normalizes a `FalkorDB` parameter header so the query parses:
/// ensures the mandatory `CYPHER` prefix and replaces comma separators
/// between `name=value` pairs with spaces (`FalkorDB` accepts spaces only).
fn normalize_parameter_header(query: &str) -> Cow<'_, str> {
    let Some(caps) = param_header_regex().captures(query) else {
        return Cow::Borrowed(query);
    };

    let pairs = caps.get(1).map_or("", |m| m.as_str());
    let rest = caps.get(2).map_or(query, |m| &query[m.start()..]);
    Cow::Owned(format!("CYPHER {} {rest}", strip_top_level_commas(pairs).trim()))
}

/// Replaces commas outside quoted values and brackets with spaces,
/// collapsing runs of whitespace outside quotes.
fn strip_top_level_commas(pairs: &str) -> String {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0_i32;
    let mut out = String::with_capacity(pairs.len());
    for mut c in pairs.chars() {
        match quote {
            // Inside a quoted value a backslash escapes the next character (`'it\'s'`).
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' => quote = Some(c),
                '[' | '{' | '(' => depth += 1,
                ']' | '}' | ')' => depth = (depth - 1).max(0),
                ',' if depth == 0 => c = ' ',
                _ => {}
            },
        }
        if quote.is_none() && c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn extract_fenced_block(response: &str) -> Option<&str> {
    let start = response.find("```")?;
    let after_opening_fence = &response[start + 3..];
    // The rest of the opening line is a language tag (```cypher) only if it is a single word
    // that isn't a Cypher keyword; otherwise the query starts right after the backticks.
    let first_line_end = after_opening_fence.find('\n');
    let first_line = after_opening_fence[..first_line_end.unwrap_or(after_opening_fence.len())].trim();
    let is_language_tag = first_line
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '.'))
        && !starts_with_cypher_keyword(first_line);
    let content_start = match first_line_end {
        Some(newline) if is_language_tag => newline + 1,
        _ => 0,
    };
    let content = &after_opening_fence[content_start..];
    let end = content.find("```").unwrap_or(content.len());
    Some(&content[..end])
}

fn strip_known_prefixes(mut query: &str) -> &str {
    loop {
        let trimmed = query.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        let Some(prefix_len) = ["cypher query:", "cypher:", "query:", "generated query:", "generated cypher:"]
            .iter()
            .find_map(|prefix| lower.starts_with(prefix).then_some(prefix.len()))
        else {
            return trimmed;
        };
        query = &trimmed[prefix_len..];
    }
}

fn strip_surrounding_quotes(mut query: &str) -> &str {
    loop {
        let trimmed = query.trim();
        let Some(first) = trimmed.chars().next() else {
            return trimmed;
        };
        let Some(last) = trimmed.chars().last() else {
            return trimmed;
        };

        let matching_quotes = matches!((first, last), ('"', '"') | ('\'', '\'') | ('`', '`'));
        if !matching_quotes || trimmed.len() < 2 {
            return trimmed;
        }

        query = &trimmed[first.len_utf8()..trimmed.len() - last.len_utf8()];
    }
}

/// Clause keywords a generated query can start with. `LOAD` only counts as `LOAD CSV`.
const QUERY_START_KEYWORDS: [&str; 9] = [
    "match", "optional", "call", "return", "with", "unwind", "create", "merge", "load",
];

/// Drops prose the model wrote before the query (`Here is the query: MATCH ...`).
///
/// Clause keywords are also ordinary English words ("return every person", "with a
/// filter"), so the start is chosen in this order:
/// 1. the earliest keyword that is clearly a clause: followed by clause syntax (`match (`),
///    or written in upper case and either starting a line or introduced by a colon
///    (`... the query: MATCH`), even when a keyword appears earlier in the prose (`The RETURN
///    clause is used in the query: MATCH ...`);
/// 2. otherwise the earliest keyword that looks like a clause: written in upper case, or
///    starting a line (also right after a comment);
/// 3. otherwise the earliest keyword introduced by a colon (`here it is: return 1`);
/// 4. otherwise the earliest keyword, as before.
///
/// So a colon later in the reply (an `Explanation:` line after the query, or a colon inside
/// a string) doesn't move the start past the query.
///
/// Keywords inside `//` and `/* */` comments in the prose are never the start, nor are
/// keywords inside a string that comes after an unquoted keyword (`return 'MATCH (n)'`).
fn trim_to_first_cypher_keyword(query: &str) -> &str {
    // Comments before the query are skipped: `// RETURN is a note\nMATCH ...`, `/* scan */ match ...`.
    let trimmed = skip_leading_comments(query);
    if starts_with_cypher_keyword(trimmed) || param_header_regex().is_match(trimmed) {
        return trimmed;
    }

    // Prose isn't tokenised as Cypher: an apostrophe in "Here's the query:" is not a string
    // delimiter. Only comments are recognised, and only where a comment can start in prose.
    let lower = trimmed.to_ascii_lowercase();
    let comments = prose_comment_spans(trimmed);
    let in_comment = |index: usize| comments.iter().any(|span| span.contains(&index));
    let mut candidates: Vec<(usize, &str)> = QUERY_START_KEYWORDS
        .iter()
        .flat_map(|keyword| find_words(&lower, keyword).map(move |index| (index, *keyword)))
        .filter(|&(index, _)| !in_comment(index))
        .filter(|&(index, keyword)| keyword != "load" || is_load_csv(&lower[index..]))
        .collect();
    // Once a keyword outside quotes has been seen, a keyword inside a string after it belongs to
    // that query's data (`return 'MATCH (n)' AS result`) and can't be where the query starts.
    let literals = prose_literal_spans(trimmed, &comments);
    let in_literal = |index: usize| literals.iter().any(|span| span.contains(&index));
    let first_unquoted = candidates
        .iter()
        .map(|&(index, _)| index)
        .filter(|&index| !in_literal(index))
        .min();
    candidates.retain(|&(index, _)| !in_literal(index) || first_unquoted.is_none_or(|first| index < first));
    let introduced_by_colon = |&(index, _): &(usize, &str)| {
        let before = &trimmed[..index];
        before.ends_with(char::is_whitespace) && before.trim_end().ends_with(':')
    };
    let written_like_cypher = |&(index, keyword): &(usize, &str)| {
        trimmed[index..index + keyword.len()]
            .bytes()
            .all(|byte| byte.is_ascii_uppercase())
            || followed_by_clause_syntax(keyword, &lower[index + keyword.len()..])
    };
    let at_line_start = |&(index, _): &(usize, &str)| {
        let before = trimmed[..index].trim_end_matches([' ', '\t']);
        before.is_empty() || before.ends_with('\n') || before.ends_with("*/")
    };
    let looks_like_clause = |candidate: &(usize, &str)| written_like_cypher(candidate) || at_line_start(candidate);
    let earliest = |filter: &dyn Fn(&(usize, &str)) -> bool| {
        candidates
            .iter()
            .filter(|candidate| filter(candidate))
            .map(|&(index, _)| index)
            .min()
    };

    // The earliest keyword that clearly starts a clause wins: one followed by clause syntax
    // (`MATCH (`), one written like Cypher at the start of a line, or one written like Cypher
    // right after a colon ("Query: MATCH ..."). Keywords that only look like a clause in
    // English come after, so neither an "Explanation: MATCH finds ..." after the query nor a
    // "Tip: Match ..." inside a string can take the place of a query that starts earlier.
    let clearly_a_clause = |candidate: &(usize, &str)| {
        let (index, keyword) = *candidate;
        followed_by_clause_syntax(keyword, &lower[index + keyword.len()..])
            || (written_like_cypher(candidate) && (at_line_start(candidate) || introduced_by_colon(candidate)))
    };
    earliest(&clearly_a_clause)
        .or_else(|| earliest(&looks_like_clause))
        .or_else(|| earliest(&introduced_by_colon))
        .or_else(|| earliest(&|_| true))
        .map_or(trimmed, |index| &trimmed[index..])
}

/// Byte ranges of the `//` and `/* */` comments in text that mixes prose and Cypher. A comment
/// only starts at the beginning of the text or after whitespace, so `http://` in prose is not
/// one; quotes are not tracked, since prose apostrophes aren't string delimiters.
fn prose_comment_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let can_start = i == 0 || bytes[i - 1].is_ascii_whitespace();
        let end = match (bytes[i], bytes[i + 1]) {
            (b'/', b'/') if can_start => Some(text[i..].find('\n').map_or(bytes.len(), |offset| i + offset)),
            (b'/', b'*') if can_start => {
                Some(text[i + 2..].find("*/").map_or(bytes.len(), |offset| i + 2 + offset + 2))
            }
            _ => None,
        };
        if let Some(end) = end {
            spans.push(i..end);
            i = end;
        } else {
            i += 1;
        }
    }
    spans
}

/// Byte ranges of the closed `'...'` and `"..."` strings in text that mixes prose and Cypher,
/// quotes included. A string only opens where a word can't continue, so the apostrophe in
/// "here's" or "users'" is not one, and never inside one of the `comments`.
fn prose_literal_spans(
    text: &str,
    comments: &[std::ops::Range<usize>],
) -> Vec<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(comment) = comments.iter().find(|span| span.contains(&i)) {
            i = comment.end;
            continue;
        }
        let opens = matches!(bytes[i], b'\'' | b'"')
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'));
        if opens {
            let quote = bytes[i];
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != quote {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            if j < bytes.len() {
                spans.push(i..j + 1);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    spans
}

/// Whether `rest` (lower-cased, right after `keyword`) continues the way that clause does in
/// Cypher: `match (`, `optional match`, `create (`, `merge (`, `unwind [` / `unwind $`, or
/// `call db.labels(` / `call {`. `return` and `with` are left out: what follows them in Cypher
/// (`return n`) looks like English too.
fn followed_by_clause_syntax(
    keyword: &str,
    rest: &str,
) -> bool {
    let rest = rest.trim_start();
    match keyword {
        "match" | "create" | "merge" => rest.starts_with('('),
        "optional" => rest.strip_prefix("match").is_some_and(|after| is_word_boundary(after, 0)),
        "unwind" => rest.starts_with(['[', '$']),
        "call" => {
            let name_len = rest
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
                .count();
            rest.starts_with('{') || (rest[..name_len].contains('.') && rest[name_len..].trim_start().starts_with('('))
        }
        _ => false,
    }
}

/// `query` without the whitespace and `//` / `/* */` comments it starts with.
fn skip_leading_comments(query: &str) -> &str {
    let mut rest = query.trim_start();
    loop {
        if let Some(comment) = rest.strip_prefix("//") {
            rest = comment.find('\n').map_or("", |newline| &comment[newline + 1..]).trim_start();
        } else if let Some(comment) = rest.strip_prefix("/*") {
            let Some(end) = comment.find("*/") else {
                return rest;
            };
            rest = comment[end + 2..].trim_start();
        } else {
            return rest;
        }
    }
}

fn starts_with_cypher_keyword(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    QUERY_START_KEYWORDS.iter().any(|keyword| {
        lower.starts_with(keyword)
            && is_word_boundary(&lower, keyword.len())
            && (*keyword != "load" || is_load_csv(&lower))
    })
}

/// Whether `lower` (lower-cased) starts with the clause `load csv` (not `load csvs`).
fn is_load_csv(lower: &str) -> bool {
    lower.strip_prefix("load").is_some_and(|rest| {
        rest.starts_with(char::is_whitespace)
            && rest
                .trim_start()
                .strip_prefix("csv")
                .is_some_and(|after| is_word_boundary(after, 0))
    })
}

/// Byte offsets of every whole-word occurrence of `needle` in `haystack`.
fn find_words<'a>(
    haystack: &'a str,
    needle: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    haystack.match_indices(needle).filter_map(move |(index, _)| {
        let before_is_boundary = index == 0 || is_word_boundary(haystack, index - 1);
        let after_is_boundary = is_word_boundary(haystack, index + needle.len());
        (before_is_boundary && after_is_boundary).then_some(index)
    })
}

fn is_word_boundary(
    value: &str,
    index: usize,
) -> bool {
    value
        .as_bytes()
        .get(index)
        .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
}

/// Cuts an explanation the model appended after the query (`... RETURN n Note: ...`).
///
/// A marker only counts in executable code at nesting depth 0: the same words are legal
/// inside the query, as a map key (`{note: 'vip'}`) or inside a string (`'Release Note: v2'`).
fn strip_explanation_suffix(query: &str) -> &str {
    let lower = query.to_ascii_lowercase();
    let regions = regions(query);
    let mut depth_before = Vec::with_capacity(query.len());
    let mut depth = 0_i32;
    for (byte, region) in query.bytes().zip(&regions) {
        depth_before.push(depth);
        if *region == Region::Code {
            match byte {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                _ => {}
            }
        }
    }

    ["explanation:", "note:", "rationale:"]
        .iter()
        .flat_map(|marker| lower.match_indices(marker).map(|(index, _)| index))
        .filter(|&index| {
            // An explanation reads "Note: text"; with no space after the colon the same word is a
            // label predicate (`WHERE note:Person`), which is part of the query.
            let after_colon = lower[index..].find(':').map_or(index, |colon| index + colon + 1);
            index > 0
                && matches!(query.as_bytes()[index - 1], b' ' | b'\n' | b'\t' | b'\r')
                && query.as_bytes().get(after_colon).is_none_or(u8::is_ascii_whitespace)
                && regions[index] == Region::Code
                && depth_before[index] <= 0
        })
        .min()
        .map_or(query, |index| &query[..index - 1])
}

/// Executes a Cypher query against the graph database
///
/// # Errors
///
/// Returns an error if connection fails, query execution fails, or task spawning fails
pub async fn execute_cypher_query(
    query: &str,
    graph_name: &str,
    falkordb_connection: &str,
    read_only: bool,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let connection_info: FalkorConnectionInfo = falkordb_connection
        .try_into()
        .map_err(|e| format!("Invalid connection info: {e}"))?;

    let client = build_falkordb_async_client(connection_info)
        .await
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let graph_name = graph_name.to_string();
    let query = query.to_string();

    let result = tokio::task::spawn_blocking(move || execute_query_blocking(&client, &graph_name, &query, read_only))
        .await
        .map_err(|e| format!("Failed to execute blocking task: {e}"))??;

    let formatted_result = format_query_records(&result);
    Ok(formatted_result)
}

/// Generates a final answer using AI based on the query and results
///
/// # Errors
///
/// Returns an error if the AI chat request fails
pub async fn generate_final_answer(
    chat_request: &ChatRequest,
    cypher_query: &str,
    cypher_result: &str,
    client: &GenAiClient,
    model: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut usage = TokenUsage::new();
    generate_final_answer_with_usage(chat_request, cypher_query, cypher_result, client, model, &mut usage).await
}

/// Generates a final answer, accumulating the token usage of the call.
///
/// Behaves like [`generate_final_answer`] but also records the [`TokenUsage`]
/// consumed by the answer-generation LLM call into `token_usage`.
///
/// # Errors
///
/// Returns an error if the AI chat request fails
pub async fn generate_final_answer_with_usage(
    chat_request: &ChatRequest,
    cypher_query: &str,
    cypher_result: &str,
    client: &GenAiClient,
    model: &str,
    token_usage: &mut TokenUsage,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let (answer, _confidence) =
        generate_final_answer_with_confidence(chat_request, cypher_query, cypher_result, client, model, token_usage)
            .await?;
    Ok(answer)
}

/// Generates a final answer, returning both the prose answer and the model's
/// self-reported confidence (0-100) that the answer is correct given the data.
///
/// The confidence is parsed from a trailing `CONFIDENCE: <0-100>` marker emitted
/// by the answer prompt and stripped from the returned answer. Returns `None`
/// when the model does not emit a marker.
///
/// # Errors
///
/// Returns an error if the AI chat request fails
pub async fn generate_final_answer_with_confidence(
    chat_request: &ChatRequest,
    cypher_query: &str,
    cypher_result: &str,
    client: &GenAiClient,
    model: &str,
    token_usage: &mut TokenUsage,
) -> Result<(String, Option<u8>), Box<dyn Error + Send + Sync>> {
    let model = &normalize_model_name(model);
    let genai_chat_request = create_answer_chat_request(chat_request, cypher_query, cypher_result);

    let chat_response = client
        .exec_chat(model, genai_chat_request, None)
        .await
        .map_err(|e| format!("Chat request failed: {e}"))?;

    token_usage.add_genai_usage(&chat_response.usage);

    let answer = chat_response
        .into_first_text()
        .unwrap_or_else(|| "Unable to generate answer".to_string());

    Ok(parse_answer_confidence(&answer))
}

/// Creates a `GenAI` client with optional custom API key
///
/// # Panics
///
/// Panics if the HTTP client cannot be built, for example when the TLS backend fails to
/// initialize, as `genai` itself did before 0.7.
#[must_use]
pub fn create_genai_client(api_key: Option<&str>) -> GenAiClient {
    create_genai_client_with_endpoint(api_key, None)
}

/// Creates a `GenAI` client with optional custom API key and provider endpoint.
///
/// # Panics
///
/// Panics if the HTTP client cannot be built, for example when the TLS backend fails to
/// initialize, as `genai` itself did before 0.7.
#[must_use]
pub fn create_genai_client_with_endpoint(
    api_key: Option<&str>,
    llm_endpoint: Option<&str>,
) -> GenAiClient {
    build_genai_client(api_key, llm_endpoint, None)
}

/// Creates a `GenAI` client whose API key is sent only to `key_provider`.
///
/// Requests to any other provider get no custom key, so `genai` falls back to that
/// provider's own environment variable (for example `ANTHROPIC_API_KEY`). Use this
/// whenever one client may talk to several providers, such as when listing models,
/// so that a key issued by one provider is never sent to another.
///
/// # Panics
///
/// Panics if the HTTP client cannot be built, for example when the TLS backend fails to
/// initialize, as `genai` itself did before 0.7.
#[must_use]
pub fn create_genai_client_for_provider(
    api_key: Option<&str>,
    llm_endpoint: Option<&str>,
    key_provider: AdapterKind,
) -> GenAiClient {
    build_genai_client(api_key, llm_endpoint, Some(key_provider))
}

/// The endpoint override to use when listing `adapter`'s models: the custom endpoint only for
/// the provider it belongs to; every other provider is listed at its own endpoint.
#[must_use]
pub fn listing_endpoint_for(
    adapter: AdapterKind,
    llm_endpoint: Option<&str>,
    endpoint_provider: AdapterKind,
) -> Option<&str> {
    llm_endpoint.filter(|_| api_key_applies_to(endpoint_provider, adapter))
}

/// Whether an API key issued for `key_provider` may be sent to `adapter`.
///
/// Adapters that are different APIs of the same provider (`OpenAI` and its Responses API,
/// `Gemini` and its Interactions API) share a key.
#[must_use]
pub fn api_key_applies_to(
    key_provider: AdapterKind,
    adapter: AdapterKind,
) -> bool {
    const fn provider_of(kind: AdapterKind) -> AdapterKind {
        match kind {
            AdapterKind::OpenAIResp => AdapterKind::OpenAI,
            AdapterKind::GeminiIx => AdapterKind::Gemini,
            other => other,
        }
    }
    provider_of(key_provider) == provider_of(adapter)
}

/// A `GenAI` client builder whose HTTP client does not follow redirects.
///
/// An application may let its users choose the LLM endpoint but restrict which hosts are
/// allowed. Following a redirect would send the request, and with `307`/`308` the prompt and the
/// graph schema too, to a host the application never checked. LLM APIs do not need redirects;
/// one is reported as an error, like any other unsuccessful status.
fn genai_client_builder() -> genai::ClientBuilder {
    let http_client = llm_http::Client::builder()
        .redirect(llm_http::redirect::Policy::none())
        .build()
        .expect(GENAI_CLIENT_BUILD_FAILED);
    GenAiClient::builder().with_reqwest(http_client)
}

fn build_genai_client(
    api_key: Option<&str>,
    llm_endpoint: Option<&str>,
    key_provider: Option<AdapterKind>,
) -> GenAiClient {
    let has_api_key = api_key.is_some();
    let has_endpoint = llm_endpoint.is_some_and(|endpoint| !endpoint.trim().is_empty());

    if !has_api_key && !has_endpoint {
        return genai_client_builder().build().expect(GENAI_CLIENT_BUILD_FAILED);
    }

    let mut builder = genai_client_builder();

    if let Some(key) = api_key {
        let key = key.to_string();
        let auth_resolver = AuthResolver::from_resolver_fn(
            move |model_iden: ModelIden| -> Result<Option<AuthData>, genai::resolver::Error> {
                let ModelIden {
                    adapter_kind,
                    model_name,
                } = model_iden;
                if let Some(key_provider) = key_provider.filter(|&p| !api_key_applies_to(p, adapter_kind)) {
                    tracing::info!(
                        "Not sending the {key_provider} API key to {adapter_kind} (model: {model_name}); using its default auth"
                    );
                    return Ok(None);
                }
                tracing::info!("Using custom auth provider for {adapter_kind} (model: {model_name})");
                Ok(Some(AuthData::from_single(key.clone())))
            },
        );
        builder = builder.with_auth_resolver(auth_resolver);
    }

    if let Some(endpoint) = llm_endpoint.and_then(normalize_llm_endpoint) {
        let service_target_resolver = ServiceTargetResolver::from_resolver_fn(
            move |mut service_target: genai::ServiceTarget| -> Result<genai::ServiceTarget, genai::resolver::Error> {
                // A custom endpoint belongs to the key's provider. Other providers keep their own
                // endpoint, so the credentials they fall back to never reach the custom server.
                if key_provider.is_none_or(|p| api_key_applies_to(p, service_target.model.adapter_kind)) {
                    service_target.endpoint = Endpoint::from_owned(endpoint.clone());
                }
                Ok(service_target)
            },
        );
        builder = builder.with_service_target_resolver(service_target_resolver);
    }

    builder.build().expect(GENAI_CLIENT_BUILD_FAILED)
}

/// Why building a `GenAI` client can panic: `genai` reports a failure to build its HTTP client.
const GENAI_CLIENT_BUILD_FAILED: &str = "failed to build the GenAI HTTP client";

/// Providers whose single-colon model names (`openai:gpt-4o-mini`) are rewritten to genai's
/// `provider::model` form: the cloud providers, plus `ollama:` itself as an explicit
/// namespace. Other names before a single colon are Ollama tags, such as `mistral:7b` or
/// `qwen2.5:7b`, and stay as they are.
///
/// A local Ollama model named after one of the cloud providers, such as `deepseek:latest` or
/// `groq:latest`, is therefore sent to that cloud provider. Prefix it with `ollama:` to use
/// the local model: `ollama:deepseek:latest` (or `ollama::deepseek:latest`).
const SINGLE_COLON_PROVIDERS: [&str; 8] =
    ["openai", "anthropic", "gemini", "groq", "cohere", "deepseek", "xai", "ollama"];

/// Accepts `provider:model` as well as genai's `provider::model`.
///
/// genai only treats `::` as a provider namespace; with one colon it falls back to Ollama, so
/// `openai:gpt-4o-mini` was sent to a local Ollama server. Names that already use `::`, have
/// no provider prefix, or are Ollama tags (`llama3:8b`) are returned unchanged.
#[must_use]
pub fn normalize_model_name(model: &str) -> String {
    match model.split_once(':') {
        Some((provider, name))
            if !name.starts_with(':') && SINGLE_COLON_PROVIDERS.contains(&provider.to_ascii_lowercase().as_str()) =>
        {
            format!("{}::{name}", provider.to_ascii_lowercase())
        }
        _ => model.to_string(),
    }
}

fn normalize_llm_endpoint(endpoint: &str) -> Option<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return None;
    }

    Some(if endpoint.ends_with('/') {
        endpoint.to_string()
    } else {
        format!("{endpoint}/")
    })
}

/// The provider a model name belongs to.
///
/// That is `provider::model`, `provider:model` for the providers in [`SINGLE_COLON_PROVIDERS`],
/// or genai's name-based detection (`gpt-4o` → `OpenAI`): the provider
/// [`normalize_model_name`] makes genai chat with, so listing and chat agree.
#[must_use]
pub fn model_provider(model: &str) -> Option<AdapterKind> {
    AdapterKind::from_model(&normalize_model_name(model)).ok()
}

// Private helper functions

#[must_use]
fn create_cypher_query_chat_request_with_skills(
    chat_request: &ChatRequest,
    ontology: &str,
    skill_catalog: Option<&SkillCatalog>,
    udfs: &str,
    use_tools: bool,
) -> genai::chat::ChatRequest {
    let mut chat_req = genai::chat::ChatRequest::default();

    for (index, message) in chat_request.messages.iter().enumerate() {
        let is_last_user_message = index == chat_request.messages.len() - 1 && message.role == ChatRole::User;

        let genai_message = match message.role {
            ChatRole::User => {
                if is_last_user_message {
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

    // Build the skills catalog text for the prompt
    let skills_text = match skill_catalog {
        Some(catalog) if !catalog.is_empty() => {
            if use_tools {
                // Tool-calling mode: compact catalog, LLM will call read_skill for details
                catalog.render_catalog()
            } else {
                // Fallback mode: inject full content for providers without tool support
                catalog.render_all_content()
            }
        }
        _ => String::new(),
    };

    let system_prompt = TemplateEngine::render_system_prompt_with_context(ontology, &skills_text, udfs);
    chat_req = chat_req.with_system(system_prompt);

    chat_req
}

fn create_answer_chat_request(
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

    chat_req
}

fn process_last_user_message(question: &str) -> String {
    TemplateEngine::render_user_prompt(question)
}

fn process_last_request_prompt(
    content: &str,
    cypher_query: &str,
    cypher_result: &str,
) -> String {
    TemplateEngine::render_last_request_prompt(content, cypher_query, cypher_result)
}

fn execute_query_blocking(
    client: &FalkorAsyncClient,
    graph_name: &str,
    query: &str,
    read_only: bool,
) -> Result<Vec<Vec<falkordb::FalkorValue>>, Box<dyn Error + Send + Sync>> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| format!("Failed to create runtime: {e}"))?;

    rt.block_on(async {
        let mut graph = client.select_graph(graph_name);
        let query_result = if read_only {
            graph
                .ro_query(query)
                .execute()
                .await
                .map_err(|e| format!("Query execution failed: {e}"))?
        } else {
            graph
                .query(query)
                .execute()
                .await
                .map_err(|e| format!("Query execution failed: {e}"))?
        };

        Ok(rows_lossy(query_result.data))
    })
}

/// Lists available model names for a specific AI provider.
///
/// The result combines two sources:
/// 1. The *dynamic* list returned by `genai` (a live, usually authenticated request to
///    the provider — see [`crate::models_catalog`]).
/// 2. A *curated static* fallback list of well-known models for the provider.
///
/// Dynamic models keep their provider-native ordering and appear first; curated models
/// not already present are appended. This means the function returns useful results even
/// when no API key is configured (the dynamic call fails but the curated list is used).
///
/// # Arguments
///
/// * `adapter_kind` - The AI provider (`OpenAI`, `Ollama`, `Gemini`, `Anthropic`, `Groq`, `Cohere`)
/// * `client` - The `GenAI` client
///
/// # Returns
///
/// A vector of model names for the adapter (dynamic results merged with the curated catalog).
///
/// # Errors
///
/// Returns an error only when the dynamic listing fails *and* no curated static models
/// exist for the provider (e.g. `Ollama`). When a curated list is available, a failed
/// dynamic call is logged as a warning and the curated list is returned instead.
///
/// # Examples
///
/// ```rust,no_run
/// use text_to_cypher::core;
/// use genai::adapter::AdapterKind;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
///     let client = core::create_genai_client(None);
///     let models = core::list_adapter_models(AdapterKind::OpenAI, &client).await?;
///     println!("OpenAI models: {:?}", models);
///     Ok(())
/// }
/// ```
pub async fn list_adapter_models(
    adapter_kind: AdapterKind,
    client: &GenAiClient,
) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    list_adapter_models_with_endpoint(adapter_kind, client, None).await
}

/// Lists available model names for a specific AI provider with an optional endpoint override.
///
/// Without an endpoint override, the provider's live list is merged with the curated static
/// catalog, which is also the fallback when the live listing fails. With an override, the
/// result is exactly what that endpoint serves: the curated catalog describes the provider's
/// own service, not a custom server, so it is neither merged in nor used as a fallback.
///
/// # Errors
///
/// Without an endpoint override, returns an error only when the dynamic listing fails *and*
/// no curated static models exist for the provider. With an override, returns an error
/// whenever the endpoint can't be listed (for example, it is unreachable).
pub async fn list_adapter_models_with_endpoint(
    adapter_kind: AdapterKind,
    client: &GenAiClient,
    llm_endpoint: Option<&str>,
) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    let statics = crate::models_catalog::static_models(adapter_kind);
    let endpoint = llm_endpoint.and_then(normalize_llm_endpoint).map(Endpoint::from_owned);

    if let Some(endpoint) = endpoint {
        return client
            .all_model_names(adapter_kind, (Some(endpoint), None::<AuthData>))
            .await
            .map_err(|e| format!("Failed to fetch models for {adapter_kind} from the custom endpoint: {e}").into());
    }

    match client.all_model_names(adapter_kind, (None, None::<AuthData>)).await {
        Ok(dynamic) => Ok(crate::models_catalog::merge_models(dynamic, statics)),
        Err(e) => crate::models_catalog::static_fallback(statics).map_or_else(
            || Err(format!("Failed to fetch models for {adapter_kind}: {e}").into()),
            |models| {
                tracing::warn!("Dynamic model listing for {adapter_kind} failed ({e}); using curated static catalog");
                Ok(models)
            },
        ),
    }
}

/// Lists all available models across all supported AI providers
///
/// Each provider's dynamic results are merged with a curated static catalog (see
/// [`list_adapter_models`]), so providers with a curated list still return models even
/// when no matching API key is configured.
///
/// Every provider is queried with `client`, so a key given to [`create_genai_client`] is sent
/// to all of them. To keep a key with its own provider, build the client with
/// [`create_genai_client_for_provider`] (as `TextToCypherClient::list_all_models` does).
///
/// # Arguments
///
/// * `client` - The `GenAI` client
///
/// # Returns
///
/// A hashmap mapping adapter kinds to their available model names
///
/// # Errors
///
/// This function returns `Ok` with partial results even when individual adapters fail.
/// Individual adapter failures (only possible for providers without a curated static
/// list, e.g. `Ollama`) are logged as warnings and skipped, allowing the function to
/// continue and return results from the other providers.
///
/// # Examples
///
/// ```rust,no_run
/// use text_to_cypher::core;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
///     let client = core::create_genai_client(None);
///     let all_models = core::list_all_models(&client).await?;
///     for (kind, models) in all_models {
///         println!("{kind}: {models:?}");
///     }
///     Ok(())
/// }
/// ```
pub async fn list_all_models(
    client: &GenAiClient
) -> Result<std::collections::HashMap<AdapterKind, Vec<String>>, Box<dyn Error + Send + Sync>> {
    list_all_models_with_endpoint(client, None).await
}

/// Lists all available models across all supported AI providers with an optional endpoint override.
///
/// The override is used for every provider, so its models can appear under several providers.
/// To list a custom endpoint that belongs to one provider, use
/// [`list_all_models_with_provider_endpoint`] or [`list_adapter_models_with_endpoint`]; with a
/// client from [`create_genai_client`] and a key, note that the key is sent to every provider,
/// so prefer a client from [`create_genai_client_for_provider`].
///
/// Without an override this is [`list_all_models`]: each provider's live list merged with the
/// curated catalog. With an override each provider gets only what the endpoint serves: the
/// curated catalog is not added, and a provider the endpoint can't list is left out (see
/// [`list_adapter_models_with_endpoint`]).
///
/// # Errors
///
/// This function returns `Ok` with partial results even when individual adapters fail.
pub async fn list_all_models_with_endpoint(
    client: &GenAiClient,
    llm_endpoint: Option<&str>,
) -> Result<std::collections::HashMap<AdapterKind, Vec<String>>, Box<dyn Error + Send + Sync>> {
    list_all_models_using(client, |_| llm_endpoint).await
}

/// Lists all available models, using `llm_endpoint` only for `endpoint_provider`.
///
/// Every other provider is listed at its own endpoint, so the credentials it falls back to
/// (its environment variable) never reach the custom endpoint. This holds only when `client`
/// is scoped the same way: build it with [`create_genai_client_for_provider`] for
/// `endpoint_provider`. A client from [`create_genai_client_with_endpoint`] with an endpoint
/// still resolves that endpoint for every provider.
///
/// # Errors
///
/// This function returns `Ok` with partial results even when individual adapters fail.
pub async fn list_all_models_with_provider_endpoint(
    client: &GenAiClient,
    llm_endpoint: Option<&str>,
    endpoint_provider: AdapterKind,
) -> Result<std::collections::HashMap<AdapterKind, Vec<String>>, Box<dyn Error + Send + Sync>> {
    list_all_models_using(client, |adapter| {
        listing_endpoint_for(adapter, llm_endpoint, endpoint_provider)
    })
    .await
}

async fn list_all_models_using<'a>(
    client: &GenAiClient,
    endpoint_for: impl Fn(AdapterKind) -> Option<&'a str>,
) -> Result<std::collections::HashMap<AdapterKind, Vec<String>>, Box<dyn Error + Send + Sync>> {
    use std::collections::HashMap;

    const ADAPTERS: &[AdapterKind] = &[
        AdapterKind::OpenAI,
        AdapterKind::Ollama,
        AdapterKind::Gemini,
        AdapterKind::Anthropic,
        AdapterKind::Groq,
        AdapterKind::Cohere,
        AdapterKind::DeepSeek,
        AdapterKind::Xai,
    ];

    let mut results = HashMap::new();

    for &adapter in ADAPTERS {
        match list_adapter_models_with_endpoint(adapter, client, endpoint_for(adapter)).await {
            Ok(models) => {
                results.insert(adapter, models);
            }
            Err(e) => {
                tracing::warn!("Failed to fetch models for {adapter}: {e}");
                // Continue with other adapters even if one fails
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key `client` would send for `model`, resolved without any network call.
    async fn resolved_key(
        client: &GenAiClient,
        model: &str,
    ) -> Option<String> {
        match client.resolve_service_target(model).await.unwrap().auth {
            AuthData::Key(key) => Some(key),
            _ => None,
        }
    }

    #[tokio::test]
    async fn provider_scoped_client_sends_the_key_only_to_its_own_provider() {
        let client = create_genai_client_for_provider(Some("sk-openai"), None, AdapterKind::OpenAI);

        assert_eq!(
            resolved_key(&client, "openai::gpt-4o-mini").await.as_deref(),
            Some("sk-openai")
        );
        for model in [
            "anthropic::claude-3-5-haiku-latest",
            "gemini::gemini-2.0-flash",
            "groq::llama-3.1-8b-instant",
            "cohere::command-r",
            "deepseek::deepseek-chat",
            "xai::grok-3",
        ] {
            // The provider may still resolve its own key from the environment (for example
            // ANTHROPIC_API_KEY on a developer machine); only the OpenAI key must never appear.
            assert_ne!(
                resolved_key(&client, model).await.as_deref(),
                Some("sk-openai"),
                "the OpenAI key must not be sent for {model}"
            );
        }
    }

    #[tokio::test]
    async fn provider_scoped_client_keeps_the_key_for_the_same_providers_other_api() {
        let client = create_genai_client_for_provider(Some("sk-openai"), None, AdapterKind::OpenAI);
        assert_eq!(
            resolved_key(&client, "openai_resp::gpt-5").await.as_deref(),
            Some("sk-openai")
        );

        let client = create_genai_client_for_provider(Some("gemini-key"), None, AdapterKind::Gemini);
        assert_eq!(
            resolved_key(&client, "gemini::gemini-2.0-flash").await.as_deref(),
            Some("gemini-key")
        );
    }

    #[tokio::test]
    async fn unscoped_client_still_sends_the_key_for_its_request_model() {
        let client = create_genai_client_with_endpoint(Some("sk-openai"), None);
        assert_eq!(
            resolved_key(&client, "openai::gpt-4o-mini").await.as_deref(),
            Some("sk-openai")
        );
    }

    #[test]
    fn api_key_applies_to_matches_providers() {
        assert!(api_key_applies_to(AdapterKind::OpenAI, AdapterKind::OpenAI));
        assert!(api_key_applies_to(AdapterKind::OpenAI, AdapterKind::OpenAIResp));
        assert!(api_key_applies_to(AdapterKind::GeminiIx, AdapterKind::Gemini));
        assert!(!api_key_applies_to(AdapterKind::OpenAI, AdapterKind::Anthropic));
        assert!(!api_key_applies_to(AdapterKind::Anthropic, AdapterKind::Gemini));
    }

    #[test]
    fn parse_answer_confidence_extracts_and_strips_marker() {
        let (answer, confidence) = parse_answer_confidence("The route is A to C to D.\nCONFIDENCE: 85");
        assert_eq!(answer, "The route is A to C to D.");
        assert_eq!(confidence, Some(85));
    }

    #[test]
    fn parse_answer_confidence_clamps_and_handles_missing() {
        let (_, over) = parse_answer_confidence("Answer. CONFIDENCE: 250");
        assert_eq!(over, Some(100));

        let (answer, none) = parse_answer_confidence("Just an answer with no marker.");
        assert_eq!(answer, "Just an answer with no marker.");
        assert_eq!(none, None);
    }

    #[test]
    fn clean_generated_cypher_response_strips_surrounding_quotes() {
        assert_eq!(
            clean_generated_cypher_response("\"MATCH (n) RETURN count(n)\""),
            "MATCH (n) RETURN count(n)"
        );
    }

    #[test]
    fn clean_generated_cypher_response_extracts_fenced_query() {
        assert_eq!(
            clean_generated_cypher_response("```cypher\nMATCH (n) RETURN n\n```"),
            "MATCH (n) RETURN n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_strips_explanation_suffix() {
        assert_eq!(
            clean_generated_cypher_response("MATCH (n) RETURN count(n) Explanation: this counts all nodes"),
            "MATCH (n) RETURN count(n)"
        );
    }

    #[test]
    fn clean_generated_cypher_response_adds_missing_cypher_prefix_to_param_header() {
        assert_eq!(
            clean_generated_cypher_response(
                "sourceCode='MAD' , targetCode='BUD' MATCH (src:airport {code: $sourceCode}) RETURN src.code"
            ),
            "CYPHER sourceCode='MAD' targetCode='BUD' MATCH (src:airport {code: $sourceCode}) RETURN src.code"
        );
    }

    #[test]
    fn clean_generated_cypher_response_removes_commas_from_param_header() {
        assert_eq!(
            clean_generated_cypher_response("CYPHER a='x', b=2, ids=[1,2,3] MATCH (n) RETURN n"),
            "CYPHER a='x' b=2 ids=[1,2,3] MATCH (n) RETURN n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_preserves_commas_in_quoted_param_values() {
        assert_eq!(
            clean_generated_cypher_response("name='Doe, John', city=\"a, b\" MATCH (n {name: $name}) RETURN n"),
            "CYPHER name='Doe, John' city=\"a, b\" MATCH (n {name: $name}) RETURN n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_preserves_commas_in_map_param_values() {
        assert_eq!(
            clean_generated_cypher_response("opts={x:1,y:2}, ids=[1,2] MATCH (n) RETURN n"),
            "CYPHER opts={x:1,y:2} ids=[1,2] MATCH (n) RETURN n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_keeps_valid_param_header() {
        assert_eq!(
            clean_generated_cypher_response("CYPHER name='Alice' MATCH (u:User {name: $name}) RETURN u.id"),
            "CYPHER name='Alice' MATCH (u:User {name: $name}) RETURN u.id"
        );
    }

    #[test]
    fn clean_generated_cypher_response_trims_leading_prose() {
        assert_eq!(
            clean_generated_cypher_response("Here is the query you asked for: MATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_normalizes_param_header_before_create() {
        assert_eq!(
            clean_generated_cypher_response("x=1, y='a' CREATE (n {v: $x, w: $y}) RETURN n"),
            "CYPHER x=1 y='a' CREATE (n {v: $x, w: $y}) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("CYPHER x=1 MERGE (n {v: $x}) RETURN n"),
            "CYPHER x=1 MERGE (n {v: $x}) RETURN n"
        );
    }

    #[test]
    fn strip_top_level_commas_clamps_on_unmatched_closer() {
        assert_eq!(strip_top_level_commas("a=) , b=1 , c=2"), "a=) b=1 c=2");
    }

    #[test]
    fn clean_generated_cypher_response_keeps_optional_match_start() {
        assert_eq!(
            clean_generated_cypher_response("OPTIONAL MATCH (n) RETURN n"),
            "OPTIONAL MATCH (n) RETURN n"
        );
    }

    #[test]
    fn validate_generated_query_accepts_quoted_query() {
        let query = validate_generated_query("\"MATCH (n) RETURN count(n)\"").expect("quoted query should validate");
        assert_eq!(query, "MATCH (n) RETURN count(n)");
    }

    /// Run with `cargo test -- --ignored path_results`. Uses `FALKORDB_TEST_URL`
    /// (default `falkor://127.0.0.1:6379`).
    #[tokio::test]
    #[ignore = "Requires a running FalkorDB"]
    async fn path_results_are_formatted_instead_of_unparseable() {
        let connection = std::env::var("FALKORDB_TEST_URL").unwrap_or_else(|_| "falkor://127.0.0.1:6379".to_string());
        // A graph name of its own, so running the test never touches an existing graph.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let graph = format!("t2c_path_results_test_{}_{nanos}", std::process::id());
        execute_cypher_query(
            "CREATE (:Emp {n: 'boss'})-[:MANAGES]->(:Emp {n: 'dev'})",
            &graph,
            &connection,
            false,
        )
        .await
        .expect("seed the test graph");

        let result = execute_cypher_query(
            "MATCH p = (:Emp)-[:MANAGES]->(:Emp) RETURN p",
            &graph,
            &connection,
            true,
        )
        .await;
        let reversed = execute_cypher_query(
            "MATCH p = (:Emp {n: 'dev'})<-[:MANAGES]-(:Emp) RETURN p",
            &graph,
            &connection,
            true,
        )
        .await;

        let info: FalkorConnectionInfo = connection.as_str().try_into().expect("connection info");
        let client = build_falkordb_async_client(info).await.expect("client");
        client.select_graph(&graph).delete().await.expect("delete the test graph");

        let result = result.expect("path query");
        assert!(!result.contains("unparseable"), "{result}");
        assert_eq!(result, r#"(:Emp {n: "boss"})-[:MANAGES]->(:Emp {n: "dev"})"#);
        assert_eq!(
            reversed.expect("reversed path query"),
            r#"(:Emp {n: "dev"})<-[:MANAGES]-(:Emp {n: "boss"})"#
        );
    }

    #[tokio::test]
    #[ignore = "Requires valid API key"]
    async fn test_list_adapter_models_openai() {
        let client = create_genai_client(None);
        let result = list_adapter_models(AdapterKind::OpenAI, &client).await;

        assert!(result.is_ok(), "Should successfully list OpenAI models");
        let models = result.unwrap();
        assert!(!models.is_empty(), "Should have at least one model");

        // OpenAI should have common models
        assert!(models.iter().any(|m| m.contains("gpt")), "Should contain GPT models");
    }

    #[tokio::test]
    #[ignore = "Requires valid API key"]
    async fn test_list_all_models() {
        let client = create_genai_client(None);
        let result = list_all_models(&client).await;

        assert!(result.is_ok(), "Should successfully list all models");
        let all_models = result.unwrap();

        // Should have at least some adapters
        assert!(!all_models.is_empty(), "Should have at least one adapter");

        // Each adapter should have models
        for (kind, models) in &all_models {
            assert!(!models.is_empty(), "{kind} should have models");
        }
    }

    // -- Joining lines keeps the query's meaning (#5)

    #[test]
    fn clean_generated_cypher_response_drops_line_comments_before_joining_lines() {
        assert_eq!(
            clean_generated_cypher_response("```cypher\nMATCH (p:Person) // all people\nRETURN p.name\n```"),
            "MATCH (p:Person) RETURN p.name"
        );
    }

    #[test]
    fn clean_generated_cypher_response_keeps_string_contents() {
        assert_eq!(
            clean_generated_cypher_response(
                "MATCH (s:Site)\nWHERE s.url = 'http://x.io' AND s.note = 'a\nb'\nRETURN s"
            ),
            "MATCH (s:Site) WHERE s.url = 'http://x.io' AND s.note = 'a\nb' RETURN s"
        );
    }

    #[test]
    fn clean_generated_cypher_response_keeps_block_comments_inline() {
        assert_eq!(
            clean_generated_cypher_response("MATCH (n) /* every\nnode */\nRETURN n"),
            "MATCH (n) /* every node */ RETURN n"
        );
    }

    // -- Explanation markers are only cut outside the query itself (#2)

    #[test]
    fn clean_generated_cypher_response_keeps_note_as_a_map_key() {
        let query = "MATCH (p:Person { note: 'vip' }) RETURN p";
        assert_eq!(clean_generated_cypher_response(query), query);
    }

    #[test]
    fn clean_generated_cypher_response_keeps_markers_inside_strings() {
        let query = "MATCH (r:Release) WHERE r.title CONTAINS 'Release Note: v2' RETURN r";
        assert_eq!(clean_generated_cypher_response(query), query);
    }

    #[test]
    fn clean_generated_cypher_response_still_strips_trailing_notes() {
        assert_eq!(
            clean_generated_cypher_response("MATCH (p:Person { note: 'vip' }) RETURN p Note: returns VIPs"),
            "MATCH (p:Person { note: 'vip' }) RETURN p"
        );
        assert_eq!(
            clean_generated_cypher_response("MATCH (n) RETURN n\nRationale: all nodes"),
            "MATCH (n) RETURN n"
        );
    }

    // -- Prose words are not mistaken for the start of the query (#6)

    #[test]
    fn clean_generated_cypher_response_skips_keywords_used_as_english_words() {
        assert_eq!(
            clean_generated_cypher_response("Here is a query to return every person: MATCH (p:Person) RETURN p.name"),
            "MATCH (p:Person) RETURN p.name"
        );
        assert_eq!(
            clean_generated_cypher_response("Sure, with this one\nmatch (n) return n"),
            "match (n) return n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_keeps_load_csv_queries() {
        let query = "LOAD CSV WITH HEADERS FROM 'file://x.csv' AS row RETURN row.name";
        assert_eq!(clean_generated_cypher_response(query), query);
        assert_eq!(clean_generated_cypher_response(&format!("Here you go: {query}")), query);
    }

    // -- Code on the opening fence line is kept (#7)

    #[test]
    fn clean_generated_cypher_response_keeps_code_on_the_fence_line() {
        assert_eq!(
            clean_generated_cypher_response("```MATCH (n:Person)\nRETURN n.name\n```"),
            "MATCH (n:Person) RETURN n.name"
        );
        assert_eq!(
            clean_generated_cypher_response("```cypher MATCH (n) RETURN n\n```"),
            "MATCH (n) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("```Cypher\nMATCH (n) RETURN n\n```"),
            "MATCH (n) RETURN n"
        );
    }

    // -- Keywords in comments don't start the query

    #[test]
    fn clean_generated_cypher_response_ignores_keywords_in_leading_comments() {
        assert_eq!(
            clean_generated_cypher_response("// RETURN is only a note\nMATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("/* scan */ match (n) RETURN n"),
            "match (n) RETURN n"
        );
    }

    // -- LOAD CSV needs a word boundary

    #[test]
    fn load_csv_needs_a_word_boundary_after_csv() {
        assert!(is_load_csv("load csv from 'x' as r return r"));
        assert!(!is_load_csv("load csvs using the query below"));
        assert!(!is_load_csv("load csvfile from 'x'"));
        assert_eq!(
            clean_generated_cypher_response("Load CSVs using the query below:\nMATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
    }

    // -- Label predicates are not explanation markers

    #[test]
    fn clean_generated_cypher_response_keeps_note_label_predicates() {
        for query in [
            "MATCH (note) WHERE\tnote:Person RETURN note",
            "MATCH (note) WHERE note:Person RETURN note",
        ] {
            assert_eq!(clean_generated_cypher_response(query), query.replace('\t', " "));
        }
    }

    // -- An apostrophe in prose is not a string delimiter

    #[test]
    fn clean_generated_cypher_response_handles_contractions_in_prose() {
        assert_eq!(
            clean_generated_cypher_response("Here's the query:\nMATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("It's simple: MATCH (p:Person) WHERE p.name = 'Ann' RETURN p"),
            "MATCH (p:Person) WHERE p.name = 'Ann' RETURN p"
        );
        assert_eq!(
            clean_generated_cypher_response("Here's what I'd run:\n// RETURN is only a note\nMATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
    }

    #[test]
    fn clean_generated_cypher_response_ignores_keywords_inside_the_query_strings() {
        assert_eq!(
            clean_generated_cypher_response("Here is the query: return 'MATCH (n)' AS result"),
            "return 'MATCH (n)' AS result"
        );
        assert_eq!(
            clean_generated_cypher_response("Try this: return \"CREATE (n)\" AS text"),
            "return \"CREATE (n)\" AS text"
        );
        // An apostrophe inside a word is not a quote, so the query after it is still found.
        assert_eq!(
            clean_generated_cypher_response("Use with care, here's: MATCH (n) WHERE n.name = 'Bob' RETURN n"),
            "MATCH (n) WHERE n.name = 'Bob' RETURN n"
        );
        // A quote inside a prose comment doesn't open a string that hides the query.
        assert_eq!(
            clean_generated_cypher_response(
                "Here it is, with a filter. // note \"the name\nMATCH (n) WHERE n.name = \"Bob\" RETURN n"
            ),
            "MATCH (n) WHERE n.name = \"Bob\" RETURN n"
        );
    }

    // -- Parameter headers after a leading comment

    #[test]
    fn clean_generated_cypher_response_normalizes_param_headers_after_leading_comments() {
        assert_eq!(
            clean_generated_cypher_response("/* scan */ x=1 MATCH (n {v: $x}) RETURN n"),
            "CYPHER x=1 MATCH (n {v: $x}) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("// params\nCYPHER x=1 MATCH (n {v: $x}) RETURN n"),
            "CYPHER x=1 MATCH (n {v: $x}) RETURN n"
        );
    }

    // -- Escaped quotes in parameter header values

    #[test]
    fn param_header_values_keep_escaped_quotes_and_spacing() {
        assert_eq!(
            clean_generated_cypher_response(r"names=['a\'  b', 'c'] MATCH (n) WHERE n.name IN $names RETURN n"),
            r"CYPHER names=['a\'  b', 'c'] MATCH (n) WHERE n.name IN $names RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response(r"/* p */ s='x\'y,  z', n=1 MATCH (m {v: $s}) RETURN m"),
            r"CYPHER s='x\'y,  z' n=1 MATCH (m {v: $s}) RETURN m"
        );
    }

    // -- Choosing where the query starts after prose

    #[test]
    fn lowercase_clause_after_inline_prose_is_kept() {
        assert_eq!(
            clean_generated_cypher_response("Here you go, match (n) RETURN n"),
            "match (n) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("Try this, optional match (n) RETURN n"),
            "optional match (n) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("Then call db.labels() YIELD label RETURN label"),
            "call db.labels() YIELD label RETURN label"
        );
    }

    #[test]
    fn a_keyword_introduced_by_a_colon_wins_over_uppercase_prose() {
        assert_eq!(
            clean_generated_cypher_response("The RETURN clause is followed by the query: MATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
        // Among keywords after a colon, the one written like Cypher wins.
        assert_eq!(
            clean_generated_cypher_response(
                "The requested operation: return every person. Query: MATCH (n:Person) RETURN n"
            ),
            "MATCH (n:Person) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("Task: return every person. Query: match (n:Person) return n"),
            "match (n:Person) return n"
        );
        // A label right after a colon is not an introduction: there is no space.
        assert_eq!(
            clean_generated_cypher_response("Sure MATCH (n:Create) RETURN n"),
            "MATCH (n:Create) RETURN n"
        );
    }

    #[test]
    fn a_keyword_after_a_colon_later_in_the_reply_does_not_replace_the_query() {
        // An explanation written after the query.
        for note in [
            "Explanation: MATCH finds every Person node.",
            "Note: Return values are unordered.",
            "Note: With large graphs add a LIMIT.",
        ] {
            assert_eq!(
                clean_generated_cypher_response(&format!(
                    "Sure! Here is the query.\nMATCH (p:Person) RETURN p.name\n{note}"
                )),
                "MATCH (p:Person) RETURN p.name",
                "{note}"
            );
        }
        assert_eq!(
            clean_generated_cypher_response(
                "Sure! MATCH (p:Person) RETURN p.name. Explanation: MATCH finds every node."
            ),
            "MATCH (p:Person) RETURN p.name."
        );
        // A colon inside a string.
        for query in [
            "MATCH (n:Post) WHERE n.title = 'Tip: Match cuts' RETURN n",
            "MATCH (n) WHERE n.d CONTAINS 'to: return' RETURN n",
            "MATCH (n) WHERE n.d CONTAINS 'Status: match (x)' RETURN n",
        ] {
            assert_eq!(clean_generated_cypher_response(&format!("Sure! {query}")), query);
            assert_eq!(clean_generated_cypher_response(&format!("Here you go\n{query}")), query);
        }
        // A query after a colon still wins over prose, when nothing before it looks like one.
        assert_eq!(
            clean_generated_cypher_response("Here is the query: return 1"),
            "return 1"
        );
    }

    #[test]
    fn a_query_spanning_lines_after_prose_keeps_its_first_clause() {
        assert_eq!(
            clean_generated_cypher_response("Sure! MATCH (n:Person)\nRETURN n"),
            "MATCH (n:Person) RETURN n"
        );
    }

    #[test]
    fn keywords_in_comments_after_prose_are_not_the_start() {
        assert_eq!(
            clean_generated_cypher_response("Here is the query: // MATCH is just a note\nMATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
        assert_eq!(
            clean_generated_cypher_response("Here is the query: /* MATCH is only an example */ MATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
        // `//` in a URL is not a comment.
        assert_eq!(
            clean_generated_cypher_response("See https://neo4j.com/docs and run: MATCH (n) RETURN n"),
            "MATCH (n) RETURN n"
        );
    }

    #[test]
    fn load_csv_ends_a_parameter_header() {
        assert_eq!(
            clean_generated_cypher_response("CYPHER url='file://x.csv' LOAD CSV FROM $url AS row RETURN row"),
            "CYPHER url='file://x.csv' LOAD CSV FROM $url AS row RETURN row"
        );
        assert_eq!(
            clean_generated_cypher_response("url='file://x.csv' LOAD CSV FROM $url AS row RETURN row"),
            "CYPHER url='file://x.csv' LOAD CSV FROM $url AS row RETURN row"
        );
    }

    // -- `provider:model` reaches its provider (#27)

    #[test]
    fn single_colon_provider_names_are_normalized() {
        assert_eq!(normalize_model_name("openai:gpt-4o-mini"), "openai::gpt-4o-mini");
        assert_eq!(
            normalize_model_name("anthropic:claude-3-5-haiku-latest"),
            "anthropic::claude-3-5-haiku-latest"
        );
        assert_eq!(
            normalize_model_name("Gemini:gemini-2.0-flash"),
            "gemini::gemini-2.0-flash"
        );
        assert_eq!(normalize_model_name("ollama:llama3:8b"), "ollama::llama3:8b");
    }

    #[test]
    fn other_model_names_are_unchanged() {
        for model in [
            "openai::gpt-4o-mini",
            "gpt-4o-mini",
            "llama3:8b",
            "mistral:7b",
            "qwen2.5:7b",
            "deepseek-r1:8b",
        ] {
            assert_eq!(normalize_model_name(model), model);
        }
    }

    #[test]
    fn normalized_single_colon_names_resolve_to_their_provider() {
        assert_eq!(
            AdapterKind::from_model("openai:gpt-4o-mini").unwrap(),
            AdapterKind::Ollama,
            "genai's own reading"
        );
        assert_eq!(
            AdapterKind::from_model(&normalize_model_name("openai:gpt-4o-mini")).unwrap(),
            AdapterKind::OpenAI
        );
        assert_eq!(
            AdapterKind::from_model(&normalize_model_name("anthropic:claude-3-5-haiku-latest")).unwrap(),
            AdapterKind::Anthropic
        );
    }

    #[test]
    fn every_single_colon_provider_resolves_to_itself() {
        for (provider, adapter) in [
            ("openai", AdapterKind::OpenAI),
            ("anthropic", AdapterKind::Anthropic),
            ("gemini", AdapterKind::Gemini),
            ("groq", AdapterKind::Groq),
            ("cohere", AdapterKind::Cohere),
            ("deepseek", AdapterKind::DeepSeek),
            ("xai", AdapterKind::Xai),
            ("ollama", AdapterKind::Ollama),
        ] {
            let model = normalize_model_name(&format!("{provider}:some-model"));
            assert_eq!(model, format!("{provider}::some-model"));
            assert_eq!(AdapterKind::from_model(&model).unwrap(), adapter, "{provider}");
        }
        // Already in genai's form, the name is left alone (normalizing twice changes nothing).
        assert_eq!(normalize_model_name("openai::gpt-4o"), "openai::gpt-4o");
        // A provider with no model name is passed on as written; the provider rejects it.
        assert_eq!(normalize_model_name("openai:"), "openai::");
    }

    // -- Provider of a model name, and where a custom endpoint applies

    #[test]
    fn model_provider_reads_single_colon_cloud_providers() {
        assert_eq!(
            model_provider("anthropic:claude-3-5-haiku-latest"),
            Some(AdapterKind::Anthropic)
        );
        assert_eq!(model_provider("openai:gpt-4o-mini"), Some(AdapterKind::OpenAI));
        assert_eq!(model_provider("openai::gpt-4o-mini"), Some(AdapterKind::OpenAI));
        assert_eq!(model_provider("gpt-4o-mini"), Some(AdapterKind::OpenAI));
        assert_eq!(model_provider("llama3:8b"), Some(AdapterKind::Ollama));
        assert_eq!(
            model_provider("mistral:7b"),
            Some(AdapterKind::Ollama),
            "an Ollama tag, not the Mistral cloud"
        );
    }

    #[test]
    fn listing_endpoint_applies_only_to_its_provider() {
        let endpoint = Some("http://127.0.0.1:9/v1/");
        assert_eq!(
            listing_endpoint_for(AdapterKind::OpenAI, endpoint, AdapterKind::OpenAI),
            endpoint
        );
        assert_eq!(
            listing_endpoint_for(AdapterKind::Anthropic, endpoint, AdapterKind::OpenAI),
            None
        );
        assert_eq!(
            listing_endpoint_for(AdapterKind::Gemini, endpoint, AdapterKind::OpenAI),
            None
        );
    }

    #[tokio::test]
    async fn provider_scoped_client_sends_only_its_provider_to_the_custom_endpoint() {
        let client =
            create_genai_client_for_provider(Some("sk-openai"), Some("http://127.0.0.1:9/v1/"), AdapterKind::OpenAI);
        let base_url = |target: genai::ServiceTarget| target.endpoint.base_url().to_string();

        let openai = client.resolve_service_target("openai::gpt-4o-mini").await.unwrap();
        assert_eq!(base_url(openai), "http://127.0.0.1:9/v1/");
        let anthropic = client
            .resolve_service_target("anthropic::claude-3-5-haiku-latest")
            .await
            .unwrap();
        assert!(
            !base_url(anthropic).contains("127.0.0.1"),
            "Anthropic must keep its own endpoint"
        );
    }

    // -- Redirects from an LLM endpoint are refused, not followed

    /// Answers every request on a local port with `response`, and counts the requests.
    async fn serve_raw(response: String) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (endpoint, hits)
    }

    #[tokio::test]
    async fn llm_requests_do_not_follow_redirects() {
        use futures::StreamExt;
        use std::sync::atomic::Ordering;

        let (internal, internal_hits) =
            serve_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".to_string()).await;
        let chat = || genai::chat::ChatRequest::from_user("the prompt");

        for status in [301, 302, 303, 307, 308] {
            let (redirector, redirector_hits) = serve_raw(format!(
                "HTTP/1.1 {status} Redirect\r\nlocation: {internal}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            ))
            .await;

            for api_key in [Some("k"), None] {
                let client = create_genai_client_with_endpoint(api_key, Some(&redirector));

                assert!(
                    client.exec_chat("ollama::m", chat(), None).await.is_err(),
                    "chat, {status}"
                );

                let stream_failed = match client.exec_chat_stream("ollama::m", chat(), None).await {
                    Err(_) => true,
                    Ok(response) => response.stream.any(|event| async move { event.is_err() }).await,
                };
                assert!(stream_failed, "streamed chat, {status}");

                let models = list_adapter_models_with_endpoint(AdapterKind::Ollama, &client, Some(&redirector)).await;
                assert!(models.is_err(), "model list, {status}");
            }
            assert_eq!(
                redirector_hits.load(Ordering::SeqCst),
                6,
                "requests that reached the endpoint, {status}"
            );
        }
        assert_eq!(internal_hits.load(Ordering::SeqCst), 0, "a redirect was followed");
    }

    // -- Model listing with a custom endpoint returns what that endpoint serves (#30)

    /// Starts an OpenAI-compatible server on localhost that answers every request with a
    /// model list containing only `ids`, and returns its base URL.
    async fn serve_model_list(ids: &[&str]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let data: Vec<_> = ids.iter().map(|id| serde_json::json!({"id": id, "object": "model"})).collect();
        let body = serde_json::json!({"object": "list", "data": data}).to_string();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = vec![0_u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{address}/v1/")
    }

    #[tokio::test]
    async fn custom_endpoint_listing_returns_only_the_endpoints_models() {
        let endpoint = serve_model_list(&["m"]).await;
        let client = create_genai_client_with_endpoint(Some("k"), Some(&endpoint));
        let models = list_adapter_models_with_endpoint(AdapterKind::OpenAI, &client, Some(&endpoint))
            .await
            .unwrap();
        assert_eq!(models, vec!["m".to_string()], "no curated OpenAI models mixed in");
    }

    #[tokio::test]
    async fn unreachable_custom_endpoint_is_an_error_not_the_curated_list() {
        let endpoint = "http://127.0.0.1:1/";
        let client = create_genai_client_with_endpoint(Some("k"), Some(endpoint));
        let result = list_adapter_models_with_endpoint(AdapterKind::OpenAI, &client, Some(endpoint)).await;
        let error = result.expect_err("an unreachable endpoint must not return the curated catalog");
        assert!(error.to_string().contains("custom endpoint"), "{error}");
    }

    #[tokio::test]
    async fn client_lists_a_custom_endpoint_under_its_own_provider_only() {
        let endpoint = serve_model_list(&["m"]).await;
        let client =
            crate::TextToCypherClient::new("openai::m", "k", "falkor://127.0.0.1:6379").with_llm_endpoint(endpoint);
        let all = client.list_all_models().await.unwrap();
        assert_eq!(
            all,
            std::collections::HashMap::from([(AdapterKind::OpenAI, vec!["m".to_string()])])
        );
    }

    #[test]
    fn single_colon_names_chat_with_the_provider_they_are_listed_under() {
        for provider in SINGLE_COLON_PROVIDERS {
            let name = format!("{provider}:some-model");
            assert_eq!(normalize_model_name(&name), format!("{provider}::some-model"));
            assert_eq!(model_provider(&name), AdapterKind::from_lower_str(provider), "{name}");
        }
        // Ollama tags and names without a prefix are left alone.
        assert_eq!(normalize_model_name("llama3:8b"), "llama3:8b");
        assert_eq!(normalize_model_name("gpt-4o-mini"), "gpt-4o-mini");
    }

    /// The answer for a single-colon `openai:` model goes to the endpoint's `OpenAI` chat API,
    /// the protocol it is listed with, not to Ollama's `/api/chat`.
    #[tokio::test]
    async fn a_single_colon_openai_model_chats_over_the_openai_protocol() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 65536];
            let read = socket.read(&mut request).await.unwrap();
            let request_line = String::from_utf8_lossy(&request[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let body = serde_json::json!({
                "id": "x", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            request_line
        });

        let client = create_genai_client_with_endpoint(Some("k"), Some(&endpoint));
        let question = ChatRequest {
            messages: vec![crate::chat::ChatMessage {
                role: crate::chat::ChatRole::User,
                content: "How many?".to_string(),
            }],
        };
        let mut usage = TokenUsage::default();
        // Only where the request went matters here, not whether the answer parses.
        let _ =
            generate_final_answer_with_confidence(&question, "RETURN 1", "1", &client, "openai:m", &mut usage).await;

        let request_line = tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .expect("the endpoint was never called")
            .unwrap();
        assert!(request_line.contains("/v1/chat/completions"), "{request_line}");
    }

    #[tokio::test]
    async fn client_lists_a_custom_endpoint_under_a_single_colon_provider() {
        let endpoint = serve_model_list(&["m"]).await;
        let client =
            crate::TextToCypherClient::new("openai:m", "k", "falkor://127.0.0.1:6379").with_llm_endpoint(endpoint);
        let all = client.list_all_models().await.unwrap();
        assert_eq!(
            all,
            std::collections::HashMap::from([(AdapterKind::OpenAI, vec!["m".to_string()])])
        );
    }

    // -- A custom endpoint behind an unqualified model name is still listed

    #[tokio::test]
    async fn unqualified_model_on_an_openai_only_endpoint_is_an_error_with_a_hint() {
        // An OpenAI-compatible-only server (vLLM, say) with a model name genai doesn't recognise:
        // genai would chat with it over Ollama's protocol, so it must not be listed under OpenAI.
        let endpoint = serve_model_list(&["Qwen/Qwen2.5-7B-Instruct"]).await;
        let client = crate::TextToCypherClient::new("Qwen/Qwen2.5-7B-Instruct", "k", "falkor://127.0.0.1:6379")
            .with_llm_endpoint(endpoint);
        let error = client.list_all_models().await.expect_err("only an OpenAI listing would answer");
        assert!(
            error.to_string().contains("openai::Qwen/Qwen2.5-7B-Instruct"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn qualified_model_on_an_openai_only_endpoint_is_listed_under_openai() {
        let endpoint = serve_model_list(&["Qwen/Qwen2.5-7B-Instruct"]).await;
        let client = crate::TextToCypherClient::new("openai::Qwen/Qwen2.5-7B-Instruct", "k", "falkor://127.0.0.1:6379")
            .with_llm_endpoint(endpoint);
        let all = client.list_all_models().await.unwrap();
        assert_eq!(
            all,
            std::collections::HashMap::from([(AdapterKind::OpenAI, vec!["Qwen/Qwen2.5-7B-Instruct".to_string()])])
        );
    }

    #[tokio::test]
    async fn explicit_ollama_models_are_listed_with_the_ollama_protocol_only() {
        let client = crate::TextToCypherClient::new("ollama::llama3", "k", "falkor://127.0.0.1:6379")
            .with_llm_endpoint("http://127.0.0.1:1/");
        let error = client.list_all_models().await.expect_err("nothing listens on port 1");
        assert!(error.to_string().contains("Ollama"), "{error}");
    }

    /// Starts a server on localhost that answers both model-list protocols: Ollama's
    /// `/api/tags` and the OpenAI-compatible `/models`, each with one model.
    async fn serve_both_model_protocols() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = vec![0_u8; 4096];
                    let read = socket.read(&mut request).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&request[..read]);
                    let body = if request.contains("/api/tags") {
                        serde_json::json!({"models": [{"name": "llama3:8b", "model": "llama3:8b"}]})
                    } else {
                        serde_json::json!({"object": "list", "data": [{"id": "llama3:8b", "object": "model"}]})
                    }
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{address}/")
    }

    #[tokio::test]
    async fn an_endpoint_speaking_both_protocols_is_listed_once() {
        let endpoint = serve_both_model_protocols().await;
        let client =
            crate::TextToCypherClient::new("llama3", "k", "falkor://127.0.0.1:6379").with_llm_endpoint(endpoint);
        let all = client.list_all_models().await.unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(
            all.get(&AdapterKind::Ollama),
            Some(&vec!["llama3:8b".to_string()]),
            "{all:?}"
        );
    }
}
