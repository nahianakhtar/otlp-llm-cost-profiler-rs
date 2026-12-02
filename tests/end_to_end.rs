use llmprof::otlp_proto::encode;
use llmprof::prices::PriceTable;
use llmprof::report::{call_cost, Report};
use llmprof::serve::{serve_listener, State};
use llmprof::span::LlmCall;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};

const PRICES: &str = "model,input,output,cache_read,cache_write\nacme-large,3.00,15.00,0.30,3.75\nacme-small-*,0.25,1.25,0.025,0.3125\n";

fn json_doc() -> String {
    r#"{"resourceSpans":[{"resource":{"attributes":[]},"scopeSpans":[{"scope":{"name":"t"},"spans":[
      {"name":"chat acme-large","startTimeUnixNano":"1000000000","endTimeUnixNano":"3500000000",
       "attributes":[
        {"key":"gen_ai.provider.name","value":{"stringValue":"acme"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"acme-large"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"12000"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":800}},
        {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"10000"}},
        {"key":"gen_ai.response.time_to_first_chunk","value":{"doubleValue":0.5}}]},
      {"name":"chat acme-small","startTimeUnixNano":"0","endTimeUnixNano":"400000000",
       "status":{"code":2},
       "attributes":[
        {"key":"gen_ai.system","value":{"stringValue":"acme"}},
        {"key":"gen_ai.response.model","value":{"stringValue":"acme-small-2"}},
        {"key":"gen_ai.usage.prompt_tokens","value":{"intValue":"1000"}},
        {"key":"gen_ai.usage.completion_tokens","value":{"intValue":"200"}}]},
      {"name":"db query","startTimeUnixNano":"0","endTimeUnixNano":"5","attributes":[]}
    ]}]}]}"#
        .to_string()
}

fn proto_doc() -> Vec<u8> {
    let s1 = encode::span(
        "chat acme-large",
        1_000_000_000,
        3_500_000_000,
        &[
            encode::kv_str("gen_ai.provider.name", "acme"),
            encode::kv_str("gen_ai.request.model", "acme-large"),
            encode::kv_int("gen_ai.usage.input_tokens", 12000),
            encode::kv_int("gen_ai.usage.output_tokens", 800),
            encode::kv_int("gen_ai.usage.cache_read.input_tokens", 10000),
            encode::kv_double("gen_ai.response.time_to_first_chunk", 0.5),
        ],
        false,
    );
    let s2 = encode::span(
        "chat acme-small",
        0,
        400_000_000,
        &[
            encode::kv_str("gen_ai.system", "acme"),
            encode::kv_str("gen_ai.response.model", "acme-small-2"),
            encode::kv_int("gen_ai.usage.prompt_tokens", 1000),
            encode::kv_int("gen_ai.usage.completion_tokens", 200),
        ],
        true,
    );
    let s3 = encode::span("db query", 0, 5, &[], false);
    encode::request(&[s1, s2, s3])
}

#[test]
fn json_and_protobuf_decode_identically() {
    let a = llmprof::calls_from_bytes(json_doc().as_bytes()).unwrap();
    let b = llmprof::calls_from_bytes(&proto_doc()).unwrap();
    assert_eq!(a.len(), 2, "non model spans are ignored");
    assert_eq!(a, b);
    assert_eq!(a[0].ttfc_ns, Some(500_000_000));
    assert!(a[1].error);
    assert_eq!(a[1].provider, "acme");
}

#[test]
fn cost_is_exact_and_subtracts_cached_tokens() {
    let prices = PriceTable::parse(PRICES).unwrap();
    let calls = llmprof::calls_from_bytes(json_doc().as_bytes()).unwrap();
    // large: 2000 plain * 3.00 + 10000 cached * 0.30 + 800 out * 15.00, per million tokens
    // = 0.006 + 0.003 + 0.012 = 0.021000 USD
    assert_eq!(call_cost(&calls[0], &prices), Some(21_000_000_000));
    // small: 1000 * 0.25 + 200 * 1.25 = 0.00025 + 0.00025 = 0.000500 USD
    assert_eq!(call_cost(&calls[1], &prices), Some(500_000_000));
    let r = Report::build(&calls, &prices);
    assert_eq!(llmprof::money::format_usd(r.total_cost_pico), "0.021500");
    let j = r.to_json();
    assert_eq!(j["groups"][0]["cache_hit_ratio"], 0.8333);
    assert_eq!(j["groups"][0]["decode_tokens_per_s_p50"], 400.0);
}

#[test]
fn sums_over_many_calls_do_not_drift() {
    let prices = PriceTable::parse(PRICES).unwrap();
    let call = LlmCall {
        provider: "acme".into(),
        model: "acme-small-1".into(),
        operation: "chat".into(),
        input_tokens: 3,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        duration_ns: 1,
        ttfc_ns: None,
        error: false,
        group: String::new(),
    };
    let calls = vec![call; 100_000];
    let r = Report::build(&calls, &prices);
    // each call: 3 * 0.25 + 1 * 1.25 = 2.00 USD per million calls' worth of tokens => 2 micro USD
    assert_eq!(r.total_cost_pico, 100_000u128 * 2_000_000);
    assert_eq!(llmprof::money::format_usd(r.total_cost_pico), "0.200000");
}

#[test]
fn truncated_protobuf_errors_instead_of_panicking() {
    let full = proto_doc();
    for cut in 0..full.len() {
        let _ = llmprof::otlp_proto::parse(&full[..cut]);
    }
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_llmprof"))
}

#[test]
fn cli_budget_gates_set_exit_codes() {
    let dir = std::env::temp_dir().join(format!("llmprof-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let traces = dir.join("t.json");
    let prices = dir.join("p.csv");
    std::fs::write(&traces, json_doc()).unwrap();
    std::fs::write(&prices, PRICES).unwrap();
    let t = traces.to_str().unwrap();
    let p = prices.to_str().unwrap();

    let ok = bin().args(["report", t, "--prices", p]).output().unwrap();
    assert!(ok.status.success());
    assert!(String::from_utf8_lossy(&ok.stdout).contains("total cost $0.021500"));

    let over = bin()
        .args(["report", t, "--prices", p, "--max-cost-usd", "0.02"])
        .output()
        .unwrap();
    assert_eq!(over.status.code(), Some(3));

    let slow = bin()
        .args(["report", t, "--prices", p, "--max-p95-ms", "2000"])
        .output()
        .unwrap();
    assert_eq!(slow.status.code(), Some(4));

    let fine = bin()
        .args(["report", t, "--prices", p, "--max-p95-ms", "2500"])
        .output()
        .unwrap();
    assert!(fine.status.success());

    let csv = bin()
        .args(["report", t, "--prices", p, "--csv"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&csv.stdout).starts_with("provider,model,"));

    let help = bin().arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("USAGE"));
    let ver = bin().arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("llmprof 0.2.0"));

    let bad = bin().args(["report", t, "--bogus"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(1));
    std::fs::remove_dir_all(&dir).ok();
}

fn http(addr: &str, req: &[u8]) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(req).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn receiver_accepts_protobuf_and_json_then_reports() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = Arc::new(State {
        calls: Mutex::new(vec![]),
        prices: PriceTable::parse(PRICES).unwrap(),
    });
    let st = Arc::clone(&state);
    std::thread::spawn(move || serve_listener(listener, st));

    let body = proto_doc();
    let mut req = format!(
        "POST /v1/traces HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(&body);
    assert!(http(&addr, &req).starts_with("HTTP/1.1 200"));

    let jb = json_doc();
    let jreq = format!(
        "POST /v1/traces HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{jb}",
        jb.len()
    );
    assert!(http(&addr, jreq.as_bytes()).contains("{}"));

    let bad_gz = "POST /v1/traces HTTP/1.1\r\nContent-Type: application/x-protobuf\r\nContent-Encoding: gzip\r\nContent-Length: 0\r\n\r\n";
    assert!(http(&addr, bad_gz.as_bytes()).starts_with("HTTP/1.1 400"));
    let zstd = "POST /v1/traces HTTP/1.1\r\nContent-Type: application/x-protobuf\r\nContent-Encoding: zstd\r\nContent-Length: 0\r\n\r\n";
    assert!(http(&addr, zstd.as_bytes()).starts_with("HTTP/1.1 415"));

    let rep = http(&addr, b"GET /report HTTP/1.1\r\n\r\n");
    let json_part = rep.split("\r\n\r\n").nth(1).unwrap();
    let v: serde_json::Value = serde_json::from_str(json_part).unwrap();
    assert_eq!(v["total_calls"], 4);
    assert_eq!(v["total_cost_usd"], "0.043000");
    assert!(http(&addr, b"GET /nope HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
}

fn tagged_doc() -> String {
    let span = |name: &str, feature: Option<&str>, input: u64, output: u64| {
        let mut attrs = vec![
            r#"{"key":"gen_ai.request.model","value":{"stringValue":"acme-large"}}"#.to_string(),
            format!(r#"{{"key":"gen_ai.usage.input_tokens","value":{{"intValue":"{input}"}}}}"#),
            format!(r#"{{"key":"gen_ai.usage.output_tokens","value":{{"intValue":"{output}"}}}}"#),
        ];
        if let Some(f) = feature {
            attrs.push(format!(
                r#"{{"key":"app.feature","value":{{"stringValue":"{f}"}}}}"#
            ));
        }
        format!(
            r#"{{"name":"{name}","startTimeUnixNano":"0","endTimeUnixNano":"1000000","attributes":[{}]}}"#,
            attrs.join(",")
        )
    };
    format!(
        r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{},{},{}]}}]}}]}}"#,
        span("chat summarize", Some("summarize"), 1_000_000, 0),
        span("chat search", Some("search"), 0, 100_000),
        span("chat other", None, 2_000_000, 0)
    )
}

#[test]
fn group_by_splits_cost_and_rows_sum_to_total() {
    let prices = PriceTable::parse(PRICES).unwrap();
    let doc = tagged_doc();
    let plain = Report::build(&llmprof::calls_from_bytes(doc.as_bytes()).unwrap(), &prices);
    let grouped = Report::build(
        &llmprof::calls_from_bytes_grouped(doc.as_bytes(), Some("app.feature")).unwrap(),
        &prices,
    );
    assert!(!plain.grouped);
    assert!(grouped.grouped);
    assert_eq!(plain.groups.len(), 1);
    let cost = |label: &str| {
        grouped
            .groups
            .iter()
            .find(|g| g.group == label)
            .and_then(|g| g.cost_pico)
            .unwrap()
    };
    // 1M input at $3, 100k output at $15 per million tokens, 2M input at $3.
    assert_eq!(llmprof::money::format_usd(cost("summarize")), "3.000000");
    assert_eq!(llmprof::money::format_usd(cost("search")), "1.500000");
    assert_eq!(llmprof::money::format_usd(cost("(none)")), "6.000000");
    assert_eq!(grouped.total_cost_pico, plain.total_cost_pico);
    assert!(grouped.to_csv().starts_with("group,provider,model,"));
    assert_eq!(grouped.to_json()["groups"][0]["group"], "(none)");
    assert!(plain.to_json()["groups"][0].get("group").is_none());

    let by_name = llmprof::calls_from_bytes_grouped(doc.as_bytes(), Some("span.name")).unwrap();
    assert_eq!(by_name[0].group, "chat summarize");
}

#[test]
fn cli_group_by_flag() {
    let dir = std::env::temp_dir().join(format!("llmprof-group-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let traces = dir.join("t.json");
    let prices = dir.join("p.csv");
    std::fs::write(&traces, tagged_doc()).unwrap();
    std::fs::write(&prices, PRICES).unwrap();
    let out = bin()
        .args([
            "report",
            traces.to_str().unwrap(),
            "--prices",
            prices.to_str().unwrap(),
            "--group-by",
            "app.feature",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("group"));
    assert!(text.contains("summarize") && text.contains("(none)"));
    assert!(text.contains("total cost $10.500000"));
    std::fs::remove_dir_all(&dir).ok();
}

const JSON_DOC_GZ: &str = concat!(
    "1f8b0800000000000203a5944b6ec2301086f73d45e47588425aa48a4374d3c7a6429171a6c122b6537b8c8a90efde89",
    "1b28458180ea2c22cfe39bb1e74f76cc8233de0a786eb9766cfebe3b58d87cc738a2954b8fd0b91621654e98f628366e",
    "bb40cd15bd19b22ea677df25711d9c62c531e142c1a4e1b6064691c82dbe4805af5a7e3d716d286a9aef170580ae4edc",
    "f7b35f775f20f9dbe6de4a85d7b0a5941a74c965d65ab39115d82cb693b20d6f7cecdd51b2aedf7eb6ac6b9085909ec3",
    "58f8f4e03053a682e632a63fe7059877bc864cead66389660d746f4744a9718f9b16dd894749c6e318ea31cf4731828b",
    "1594167875556ff9486fa4a8d6680719d22c89557e48ebb0142bafd7c7cccaf865033d36cf66212c0ed0011539c59be6",
    "8c8a86c5f330a01dca46efbaf28226cae645b851576eeb10d47f04d5dfce358a8a679e14e34a20b5abf68ac18d930481",
    "1a4069f4655a11610313ab96097d32767bd3a866643df9fb44ee2274cf3722b90c11b8040000",
);

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

#[test]
fn receiver_accepts_gzip_bodies() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = Arc::new(State {
        calls: Mutex::new(Vec::new()),
        prices: PriceTable::parse(PRICES).unwrap(),
    });
    let st = Arc::clone(&state);
    std::thread::spawn(move || serve_listener(listener, st));

    let body = unhex(JSON_DOC_GZ);
    let mut req = format!(
        "POST /v1/traces HTTP/1.1\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(&body);
    assert!(http(&addr, &req).starts_with("HTTP/1.1 200"));

    let rep = http(&addr, b"GET /report HTTP/1.1\r\n\r\n");
    let v: serde_json::Value = serde_json::from_str(rep.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(v["total_calls"], 2);
}
