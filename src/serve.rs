//! Local OTLP/HTTP trace receiver. Point an exporter at it and read `/report` any time.
//!
//! Accepts `POST /v1/traces` with `application/x-protobuf` or `application/json`, optionally gzip compressed.
//! Binds to loopback by default; the tool refuses non loopback addresses unless told otherwise.

use crate::prices::PriceTable;
use crate::report::Report;
use crate::span::{calls_from_spans, LlmCall};
use crate::{otlp_json, otlp_proto};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_BODY: usize = 32 * 1024 * 1024;

pub struct State {
    pub calls: Mutex<Vec<LlmCall>>,
    pub prices: PriceTable,
}

struct Request {
    method: String,
    path: String,
    content_type: String,
    content_encoding: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request, (u16, String)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| (400, e.to_string()))?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let (mut len, mut ctype, mut cenc) = (0usize, String::new(), String::new());
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).map_err(|e| (400, e.to_string()))? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => {
                    len = v
                        .parse()
                        .map_err(|_| (400, "bad content-length".to_string()))?
                }
                "content-type" => ctype = v.to_ascii_lowercase(),
                "content-encoding" => cenc = v.to_ascii_lowercase(),
                "transfer-encoding" if v.eq_ignore_ascii_case("chunked") => {
                    return Err((
                        411,
                        "chunked bodies are not supported; send Content-Length".into(),
                    ))
                }
                _ => {}
            }
        }
    }
    if len > MAX_BODY {
        return Err((413, "body larger than 32 MiB".into()));
    }
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .map_err(|e| (400, e.to_string()))?;
    Ok(Request {
        method,
        path,
        content_type: ctype,
        content_encoding: cenc,
        body,
    })
}

fn respond(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

pub fn handle(mut stream: TcpStream, state: &State) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let req = match read_request(&mut stream) {
        Ok(r) => r,
        Err((code, msg)) => return respond(&mut stream, code, "text/plain", msg.as_bytes()),
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/traces") => {
            let body = match req.content_encoding.as_str() {
                "" | "identity" => req.body,
                "gzip" | "x-gzip" => match crate::gzip::decompress(&req.body, MAX_BODY) {
                    Ok(b) => b,
                    Err(e) => return respond(&mut stream, 400, "text/plain", e.as_bytes()),
                },
                _ => {
                    return respond(
                        &mut stream,
                        415,
                        "text/plain",
                        b"only gzip compression is supported; set OTEL_EXPORTER_OTLP_COMPRESSION=gzip or none",
                    )
                }
            };
            let is_json = req.content_type.starts_with("application/json");
            let parsed = if is_json {
                std::str::from_utf8(&body)
                    .map_err(|e| e.to_string())
                    .and_then(otlp_json::parse_text)
            } else if req.content_type.starts_with("application/x-protobuf")
                || req.content_type.is_empty()
            {
                otlp_proto::parse(&body)
            } else {
                return respond(
                    &mut stream,
                    415,
                    "text/plain",
                    b"use application/x-protobuf or application/json",
                );
            };
            match parsed {
                Ok(spans) => {
                    let calls = calls_from_spans(&spans);
                    if let Ok(mut all) = state.calls.lock() {
                        all.extend(calls);
                    }
                    if is_json {
                        respond(&mut stream, 200, "application/json", b"{}")
                    } else {
                        respond(&mut stream, 200, "application/x-protobuf", b"")
                    }
                }
                Err(e) => respond(&mut stream, 400, "text/plain", e.as_bytes()),
            }
        }
        ("GET", "/report") | ("GET", "/report.json") => {
            let body = match state.calls.lock() {
                Ok(all) => Report::build(&all, &state.prices).to_json().to_string(),
                Err(_) => "{}".into(),
            };
            respond(&mut stream, 200, "application/json", body.as_bytes())
        }
        ("GET", "/report.csv") => {
            let body = match state.calls.lock() {
                Ok(all) => Report::build(&all, &state.prices).to_csv(),
                Err(_) => String::new(),
            };
            respond(&mut stream, 200, "text/csv", body.as_bytes())
        }
        ("POST", "/reset") => {
            if let Ok(mut all) = state.calls.lock() {
                all.clear();
            }
            respond(&mut stream, 200, "application/json", b"{\"reset\":true}")
        }
        ("GET", "/healthz") => respond(&mut stream, 200, "text/plain", b"ok"),
        (_, "/v1/traces") => respond(&mut stream, 405, "text/plain", b"POST only"),
        _ => respond(&mut stream, 404, "text/plain", b"not found"),
    }
}

/// Bind and serve forever, one thread per connection.
pub fn run(addr: SocketAddr, allow_remote: bool, state: Arc<State>) -> Result<(), String> {
    if !addr.ip().is_loopback() && !allow_remote {
        return Err(format!(
            "{addr} is not a loopback address; pass --allow-remote if you really want that"
        ));
    }
    let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
    serve_listener(listener, state);
    Ok(())
}

pub fn serve_listener(listener: TcpListener, state: Arc<State>) {
    for stream in listener.incoming().flatten() {
        let st = Arc::clone(&state);
        std::thread::spawn(move || handle(stream, &st));
    }
}
