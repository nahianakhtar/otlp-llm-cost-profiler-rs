//! Turning OTLP spans (JSON or protobuf) into model calls.

use std::collections::HashMap;

/// A decoded attribute value. Only the scalar kinds matter for GenAI usage data.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrVal {
    Str(String),
    Int(i64),
    Double(f64),
    Bool(bool),
    Other,
}

impl AttrVal {
    fn as_u64(&self) -> Option<u64> {
        match self {
            AttrVal::Int(i) if *i >= 0 => Some(*i as u64),
            AttrVal::Double(d) if d.is_finite() && *d >= 0.0 => Some(d.round() as u64),
            AttrVal::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            AttrVal::Int(i) => Some(*i as f64),
            AttrVal::Double(d) if d.is_finite() => Some(*d),
            AttrVal::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            AttrVal::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// The span fields the profiler needs, independent of wire format.
#[derive(Debug, Clone, Default)]
pub struct RawSpan {
    pub name: String,
    pub start_ns: u64,
    pub end_ns: u64,
    pub error: bool,
    pub attrs: HashMap<String, AttrVal>,
}

/// One model call recovered from a span.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmCall {
    pub provider: String,
    pub model: String,
    pub operation: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub duration_ns: u64,
    pub ttfc_ns: Option<u64>,
    pub error: bool,
    /// Value of the `--group-by` attribute, or empty when not grouping.
    pub group: String,
}

fn first<'a>(a: &'a HashMap<String, AttrVal>, keys: &[&str]) -> Option<&'a AttrVal> {
    keys.iter().find_map(|k| a.get(*k))
}

/// Current names first, older names after, so traces from older instrumentation still count.
const PROVIDER: &[&str] = &["gen_ai.provider.name", "gen_ai.system"];
const MODEL: &[&str] = &["gen_ai.response.model", "gen_ai.request.model"];
const INPUT: &[&str] = &["gen_ai.usage.input_tokens", "gen_ai.usage.prompt_tokens"];
const OUTPUT: &[&str] = &[
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.completion_tokens",
];
const CACHE_READ: &[&str] = &[
    "gen_ai.usage.cache_read.input_tokens",
    "gen_ai.usage.cache_read_input_tokens",
];
const CACHE_WRITE: &[&str] = &[
    "gen_ai.usage.cache_write.input_tokens",
    "gen_ai.usage.cache_creation.input_tokens",
    "gen_ai.usage.cache_creation_input_tokens",
];
const REASONING: &[&str] = &["gen_ai.usage.reasoning.output_tokens"];
const TTFC: &[&str] = &["gen_ai.response.time_to_first_chunk"];

impl RawSpan {
    /// Returns a call when the span carries a model name and at least one token count.
    pub fn to_call(&self) -> Option<LlmCall> {
        let a = &self.attrs;
        let model = first(a, MODEL)?.as_str()?.to_string();
        let input = first(a, INPUT).and_then(AttrVal::as_u64);
        let output = first(a, OUTPUT).and_then(AttrVal::as_u64);
        if input.is_none() && output.is_none() {
            return None;
        }
        let num = |k: &[&str]| first(a, k).and_then(AttrVal::as_u64).unwrap_or(0);
        let ttfc_ns = first(a, TTFC)
            .and_then(AttrVal::as_f64)
            .filter(|s| *s >= 0.0)
            .map(|s| (s * 1e9).round() as u64);
        Some(LlmCall {
            provider: first(a, PROVIDER)
                .and_then(AttrVal::as_str)
                .unwrap_or("unknown")
                .to_string(),
            model,
            operation: a
                .get("gen_ai.operation.name")
                .and_then(AttrVal::as_str)
                .unwrap_or("")
                .to_string(),
            input_tokens: input.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
            cache_read_tokens: num(CACHE_READ),
            cache_write_tokens: num(CACHE_WRITE),
            reasoning_tokens: num(REASONING),
            duration_ns: self.end_ns.saturating_sub(self.start_ns),
            ttfc_ns,
            error: self.error,
            group: String::new(),
        })
    }
}

pub fn calls_from_spans(spans: &[RawSpan]) -> Vec<LlmCall> {
    calls_from_spans_grouped(spans, None)
}

/// Label used for calls that do not carry the grouping attribute, so grouped rows
/// always add up to the ungrouped total.
pub const NO_GROUP: &str = "(none)";

/// Like [`calls_from_spans`], tagging each call with the value of `group_by`.
/// `span.name` groups by span name; any other key is read from span attributes.
pub fn calls_from_spans_grouped(spans: &[RawSpan], group_by: Option<&str>) -> Vec<LlmCall> {
    spans
        .iter()
        .filter_map(|s| {
            let mut c = s.to_call()?;
            if let Some(key) = group_by {
                let label = if key == "span.name" {
                    Some(s.name.clone()).filter(|n| !n.is_empty())
                } else {
                    s.attrs.get(key).and_then(|v| match v {
                        AttrVal::Str(x) => Some(x.clone()),
                        AttrVal::Int(i) => Some(i.to_string()),
                        AttrVal::Double(d) => Some(d.to_string()),
                        AttrVal::Bool(b) => Some(b.to_string()),
                        AttrVal::Other => None,
                    })
                };
                c.group = label.unwrap_or_else(|| NO_GROUP.to_string());
            }
            Some(c)
        })
        .collect()
}
