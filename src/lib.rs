//! llmprof: exact cost, latency and prompt cache profiling for OpenTelemetry GenAI traces.

pub mod gzip;
pub mod money;
pub mod otlp_json;
pub mod otlp_proto;
pub mod prices;
pub mod report;
pub mod serve;
pub mod span;

use span::{calls_from_spans_grouped, LlmCall};

/// Read a trace file in any supported form: OTLP JSON, JSON lines, or protobuf, optionally gzipped.
pub fn calls_from_bytes(bytes: &[u8]) -> Result<Vec<LlmCall>, String> {
    calls_from_bytes_grouped(bytes, None)
}

/// Same as [`calls_from_bytes`], tagging each call with the value of the `group_by` attribute.
pub fn calls_from_bytes_grouped(
    bytes: &[u8],
    group_by: Option<&str>,
) -> Result<Vec<LlmCall>, String> {
    let unzipped;
    let bytes = if gzip::is_gzip(bytes) {
        unzipped = gzip::decompress(bytes, 256 * 1024 * 1024)?;
        &unzipped[..]
    } else {
        bytes
    };
    let first = bytes.iter().find(|b| !b.is_ascii_whitespace()).copied();
    let spans = match (first, std::str::from_utf8(bytes)) {
        (Some(b'{') | Some(b'['), Ok(text)) => otlp_json::parse_text(text)?,
        _ => otlp_proto::parse(bytes)?,
    };
    Ok(calls_from_spans_grouped(&spans, group_by))
}
