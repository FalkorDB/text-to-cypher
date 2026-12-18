//! The REST API is the main service: when the optional MCP server can't start (its port is
//! taken), the process must keep running and REST must keep answering.
//!
//! Starts the real binary, so it needs neither `FalkorDB` nor an API key: `/configured-model`
//! only reads the configuration.
#![cfg(feature = "server")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the server when the test ends, whether it passes or fails.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A port that was free a moment ago. Another process could take it before the server binds
/// it; the server then exits, and the test fails showing the server log, which names the port.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A plain HTTP/1.1 GET with short deadlines; `None` while nothing answers.
fn get(
    port: u16,
    path: &str,
) -> Option<String> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(500)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

#[test]
fn rest_keeps_serving_when_the_mcp_port_is_taken() {
    // Occupy the MCP port on the address the MCP server binds.
    let taken = TcpListener::bind("0.0.0.0:0").unwrap();
    let mcp_port = taken.local_addr().unwrap().port();
    let rest_port = free_port();
    // A directory without a .env file, so only the variables set here apply.
    let workdir = tempfile::tempdir().unwrap();
    // The server logs to stdout; keep it so the test can check that MCP really failed.
    let log_path = workdir.path().join("server.log");
    let log = std::fs::File::create(&log_path).unwrap();

    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_text-to-cypher"))
            .current_dir(workdir.path())
            .env("REST_PORT", rest_port.to_string())
            .env("MCP_PORT", mcp_port.to_string())
            // MCP only starts when both are set.
            .env("DEFAULT_MODEL", "openai::gpt-4o-mini")
            .env("DEFAULT_KEY", "test-key")
            .stdout(Stdio::from(log))
            .stderr(Stdio::null())
            .spawn()
            .expect("start the server"),
    );

    let server_log = || std::fs::read_to_string(&log_path).unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    let response = loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            panic!("the server exited ({status}); server log:\n{}", server_log());
        }
        if let Some(response) = get(rest_port, "/configured-model") {
            break response;
        }
        assert!(Instant::now() < deadline, "REST did not answer within 30s");
        std::thread::sleep(Duration::from_millis(200));
    };
    // The messages show the server log rather than the response, which came from the network.
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "/configured-model did not answer 200; server log:\n{}",
        server_log()
    );
    assert!(
        response.contains("openai::gpt-4o-mini"),
        "/configured-model did not name the configured model; server log:\n{}",
        server_log()
    );

    // Wait for MCP to report the failure, so the test can't pass with MCP simply not started.
    let failure = format!("MCP server on port {mcp_port} failed");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !server_log().contains(&failure) {
        assert!(
            Instant::now() < deadline,
            "MCP did not report the busy port within 30s:\n{}",
            server_log()
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // The process must still be running and REST still answering.
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        server.0.try_wait().unwrap().is_none(),
        "the server exited after the MCP failure"
    );
    assert!(
        get(rest_port, "/configured-model").is_some_and(|r| r.starts_with("HTTP/1.1 200")),
        "REST stopped answering after the MCP failure"
    );
    drop(taken);
}
