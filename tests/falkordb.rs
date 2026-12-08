//! Integration tests against a real `FalkorDB`.
//!
//! They cover what changes when `FalkorDB` changes: schema discovery, running the generated
//! Cypher, UDF discovery, and the whole question → Cypher → result → answer flow. The LLM is a
//! local stub that replays fixed replies, so the tests are deterministic and need no API key.
//!
//! Run them with a `FalkorDB` listening on `FALKORDB_TEST_URL` (default
//! `falkor://127.0.0.1:6379`):
//!
//! ```sh
//! docker run -d -p 6379:6379 falkordb/falkordb:latest
//! cargo test --features integration --test falkordb
//! ```
#![cfg(feature = "integration")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use falkordb::{FalkorAsyncClient, FalkorClientBuilder, FalkorConnectionInfo};
use text_to_cypher::core::{discover_graph_schema, discover_udfs, execute_cypher_query};
use text_to_cypher::{ChatMessage, ChatRequest, ChatRole, TextToCypherClient};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn connection() -> String {
    std::env::var("FALKORDB_TEST_URL").unwrap_or_else(|_| "falkor://127.0.0.1:6379".to_string())
}

/// Connects to `FalkorDB`, waiting up to 30 seconds for a server that is still starting.
async fn client() -> FalkorAsyncClient {
    async fn try_connect() -> Result<FalkorAsyncClient, String> {
        let info: FalkorConnectionInfo = connection().as_str().try_into().map_err(|e| format!("{e}"))?;
        let client = FalkorClientBuilder::new_async()
            .with_connection_info(info)
            .build()
            .await
            .map_err(|e| format!("{e}"))?;
        // A server that accepts connections but is still loading does not answer yet.
        client.list_graphs().await.map_err(|e| format!("{e}"))?;
        Ok(client)
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        // Bounded, so a server that accepts the connection but never replies can't hang the test.
        let error = match tokio::time::timeout(left.min(Duration::from_secs(5)), try_connect()).await {
            Ok(Ok(client)) => return client,
            Ok(Err(error)) => error,
            Err(_) => "no reply".to_string(),
        };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !left.is_zero(),
            "FalkorDB at {} did not answer within 30 seconds: {}",
            redacted(&connection()),
            redacted(&error)
        );
        tokio::time::sleep(left.min(Duration::from_millis(500))).await;
    }
}

/// `text` with any `user:password@` in a URL hidden, so a failure never prints credentials.
fn redacted(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let (head, tail) = rest.split_at(scheme + 3);
        out.push_str(head);
        // Up to the end of the URL, not the first `/`: a password may contain `/`. Hiding a little
        // too much when a later part of the URL has an `@` is fine.
        let authority_end = tail
            .find(|c: char| c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(tail.len());
        match tail[..authority_end].rfind('@') {
            Some(at) => {
                out.push_str("***");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn credentials_are_hidden_in_failure_messages() {
    assert_eq!(redacted("falkor://127.0.0.1:6379"), "falkor://127.0.0.1:6379");
    assert_eq!(redacted("falkor://user:secret@db:6379"), "falkor://***@db:6379");
    assert_eq!(redacted("falkor://:secret@db:6379/x"), "falkor://***@db:6379/x");
    assert_eq!(redacted("falkor://u:a/b+c=@db:6379"), "falkor://***@db:6379");
    assert_eq!(
        redacted("can't reach rediss://a:b@h:1 or falkor://c@d:2"),
        "can't reach rediss://***@h:1 or falkor://***@d:2"
    );
}

/// A suffix unique to this test run. The process id alone is not enough: test runs in separate
/// containers sharing one `FalkorDB` can have the same process id.
fn run_id() -> &'static str {
    static RUN_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUN_ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{}_{nanos:x}", std::process::id())
    })
}

/// A graph name no other test, or other run, uses.
fn graph_name(test: &str) -> String {
    format!("t2c_it_{test}_{}", run_id())
}

/// Creates a small movie graph: two people, two movies, `ACTED_IN` with a `role`.
async fn seed_movies(graph: &str) {
    let client = client().await;
    let mut graph = client.select_graph(graph);
    graph
        .query(
            "CREATE (keanu:Person {name: 'Keanu Reeves', born: 1964}), \
                    (carrie:Person {name: 'Carrie-Anne Moss', born: 1967}), \
                    (matrix:Movie {title: 'The Matrix', released: 1999}), \
                    (wick:Movie {title: 'John Wick', released: 2014}), \
                    (keanu)-[:ACTED_IN {role: 'Neo'}]->(matrix), \
                    (carrie)-[:ACTED_IN {role: 'Trinity'}]->(matrix), \
                    (keanu)-[:ACTED_IN {role: 'John Wick'}]->(wick)",
        )
        .execute()
        .await
        .expect("seed the test graph");
}

async fn delete_graph(graph: &str) {
    client()
        .await
        .select_graph(graph)
        .delete()
        .await
        .expect("delete the test graph");
}

fn question(text: &str) -> ChatRequest {
    ChatRequest {
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: text.to_string(),
        }],
    }
}

/// An OpenAI-compatible endpoint that answers chat requests with `replies` in order (the last one
/// again for any extra request) and records each request body. Returns the endpoint URL.
async fn stub_llm(replies: Vec<&'static str>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        for index in 0.. {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let body = read_request_body(&mut socket).await;
            seen.lock().unwrap().push(body);
            let content = replies[index.min(replies.len() - 1)];
            let body = serde_json::json!({
                "id": "stub", "object": "chat.completion", "created": 0, "model": "stub",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": content},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (endpoint, requests)
}

/// Reads one HTTP request (headers, then `content-length` bytes) and returns its body.
async fn read_request_body(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = socket.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&request);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                return text[end + 4..].to_string();
            }
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

#[tokio::test]
async fn schema_discovery_finds_labels_relationships_and_properties() {
    let graph = graph_name("schema");
    seed_movies(&graph).await;

    let schema = discover_graph_schema(&connection(), &graph).await;
    delete_graph(&graph).await;

    let schema: serde_json::Value = serde_json::from_str(&schema.expect("discover the schema")).unwrap();
    let entity = |label: &str| {
        schema["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entity| entity["label"] == label)
            .unwrap_or_else(|| panic!("no {label} entity in {schema}"))
            .clone()
    };
    let names = |item: &serde_json::Value| -> Vec<String> {
        item["attributes"]
            .as_array()
            .map(|attributes| {
                attributes
                    .iter()
                    .map(|attribute| attribute["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };

    let person = entity("Person");
    assert!(names(&person).contains(&"name".to_string()), "{person}");
    assert!(names(&person).contains(&"born".to_string()), "{person}");
    let movie = entity("Movie");
    assert!(names(&movie).contains(&"title".to_string()), "{movie}");
    assert!(names(&movie).contains(&"released".to_string()), "{movie}");

    let relations = schema["relations"].as_array().unwrap();
    let acted_in = relations
        .iter()
        .find(|relation| relation["label"] == "ACTED_IN")
        .unwrap_or_else(|| panic!("no ACTED_IN relation in {schema}"));
    assert_eq!(acted_in["source"], "Person", "{acted_in}");
    assert_eq!(acted_in["target"], "Movie", "{acted_in}");
    assert!(names(acted_in).contains(&"role".to_string()), "{acted_in}");
}

#[tokio::test]
async fn read_queries_return_rows_and_writes_are_refused_when_read_only() {
    let graph = graph_name("execute");
    seed_movies(&graph).await;

    let rows = execute_cypher_query(
        "MATCH (p:Person)-[:ACTED_IN]->(m:Movie {title: 'The Matrix'}) RETURN p.name ORDER BY p.name",
        &graph,
        &connection(),
        true,
    )
    .await;
    let write = execute_cypher_query("CREATE (:Person {name: 'Intruder'})", &graph, &connection(), true).await;
    let people = execute_cypher_query("MATCH (p:Person) RETURN count(p)", &graph, &connection(), true).await;
    delete_graph(&graph).await;

    let rows = rows.expect("run a read query");
    assert!(rows.contains("Carrie-Anne Moss"), "{rows}");
    assert!(rows.contains("Keanu Reeves"), "{rows}");
    assert!(
        rows.find("Carrie-Anne Moss") < rows.find("Keanu Reeves"),
        "ORDER BY was not kept: {rows}"
    );
    assert!(write.is_err(), "a write ran in read-only mode: {write:?}");
    let people = people.expect("count people");
    assert_eq!(people, "2", "the write changed the graph");
}

#[tokio::test]
async fn udf_discovery_lists_a_loaded_library() {
    let client = client().await;
    let library = format!("t2c_it_{}", run_id());
    client
        .udf_load(
            &library,
            "falkor.register('Double', function (x) { return x * 2; });",
            false,
        )
        .await
        .expect("load a UDF library");

    let catalog = discover_udfs(&connection()).await;
    client.udf_delete(&library).await.expect("delete the UDF library");

    let catalog = catalog.expect("discover UDFs");
    let found = catalog
        .libraries()
        .iter()
        .find(|lib| lib.name == library)
        .unwrap_or_else(|| panic!("{library} not discovered: {catalog:?}"));
    assert!(
        found.functions.iter().any(|function| function.name == "Double"),
        "{found:?}"
    );
}

#[tokio::test]
async fn a_question_is_answered_from_the_graph() {
    let graph = graph_name("pipeline");
    seed_movies(&graph).await;
    let (endpoint, requests) = stub_llm(vec![
        "MATCH (p:Person)-[r:ACTED_IN]->(m:Movie {title: 'The Matrix'}) RETURN p.name, r.role ORDER BY p.name",
        "Carrie-Anne Moss played Trinity and Keanu Reeves played Neo.\nCONFIDENCE: 90",
    ])
    .await;

    let response = TextToCypherClient::new("openai::stub", "test-key", connection())
        .with_llm_endpoint(endpoint)
        .text_to_cypher(&graph, question("Who acted in The Matrix, and as whom?"))
        .await;
    delete_graph(&graph).await;

    let response = response.expect("answer the question");
    let result = response.cypher_result.as_deref().unwrap_or_default();
    assert!(
        result.contains("Keanu Reeves") && result.contains("Neo"),
        "{response:?}"
    );
    assert!(
        result.contains("Carrie-Anne Moss") && result.contains("Trinity"),
        "{response:?}"
    );
    assert_eq!(
        response.answer.as_deref(),
        Some("Carrie-Anne Moss played Trinity and Keanu Reeves played Neo."),
        "{response:?}"
    );
    assert_eq!(response.confidence, Some(90), "{response:?}");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "one call for the query, one for the answer");
    // The discovered schema reached the model, and the query result reached the answer call.
    assert!(
        requests[0].contains("ACTED_IN") && requests[0].contains("Movie"),
        "{}",
        requests[0]
    );
    assert!(requests[1].contains("Trinity"), "{}", requests[1]);
}

#[tokio::test]
async fn a_query_the_database_rejects_is_healed_and_answered() {
    let graph = graph_name("heal");
    seed_movies(&graph).await;
    let (endpoint, requests) = stub_llm(vec![
        "MATCH (m:Movie) RETURN no_such_function(m.title)",
        "MATCH (m:Movie) RETURN count(m)",
        "There are 2 movies.\nCONFIDENCE: 80",
    ])
    .await;

    let response = TextToCypherClient::new("openai::stub", "test-key", connection())
        .with_llm_endpoint(endpoint)
        .text_to_cypher(&graph, question("How many movies are there?"))
        .await;
    delete_graph(&graph).await;

    let response = response.expect("answer after self-healing");
    assert_eq!(
        response.cypher_query.as_deref(),
        Some("MATCH (m:Movie) RETURN count(m)"),
        "{response:?}"
    );
    assert_eq!(response.cypher_result.as_deref(), Some("2"), "{response:?}");
    assert_eq!(response.answer.as_deref(), Some("There are 2 movies."), "{response:?}");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "query, healed query, answer");
    // The healing request carries the failed query, so the model can fix it.
    assert!(requests[1].contains("no_such_function"), "{}", requests[1]);
}
