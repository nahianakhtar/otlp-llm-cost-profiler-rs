use llmprof::gzip::{crc32, gunzip};
use llmprof::prices::PriceTable;
use llmprof::serve::{serve_listener, State};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};

fn fx(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn crc32_known_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn decodes_stored_fixed_and_dynamic_blocks() {
    let plain = fx("sample.txt");
    for f in ["sample.stored.gz", "sample.fixed.gz", "sample.dynamic.gz"] {
        assert_eq!(gunzip(&fx(f), 1 << 20).unwrap(), plain, "{f}");
    }
}

#[test]
fn decodes_concatenated_members() {
    let mut both = fx("sample.fixed.gz");
    both.extend(fx("sample.dynamic.gz"));
    let out = gunzip(&both, 1 << 20).unwrap();
    let plain = fx("sample.txt");
    assert_eq!(out.len(), plain.len() * 2);
}

#[test]
fn size_cap_is_enforced() {
    for f in ["sample.stored.gz", "sample.dynamic.gz"] {
        let e = gunzip(&fx(f), 1000).unwrap_err();
        assert!(e.contains("too large"), "{f}: {e}");
    }
}

#[test]
fn corrupt_and_truncated_input_errors_never_panics() {
    let good = fx("sample.dynamic.gz");
    for cut in (0..good.len())
        .step_by(11)
        .chain(good.len() - 12..good.len())
    {
        assert!(gunzip(&good[..cut], 1 << 20).is_err(), "cut {cut}");
    }
    for i in (0..good.len()).step_by(7) {
        let mut bad = good.clone();
        bad[i] ^= 0x55;
        let _ = gunzip(&bad, 1 << 20); // must not panic; most flips fail the checksum
    }
}

fn prices() -> PriceTable {
    PriceTable::parse(
        "model,input,output,cache_read,cache_write\nacme-large,3.00,15.00,0.30,3.75\n",
    )
    .unwrap()
}

#[test]
fn receiver_accepts_gzip_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(State {
        calls: Mutex::new(vec![]),
        prices: prices(),
    });
    std::thread::spawn(move || serve_listener(listener, state));
    let send = |req: Vec<u8>| {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(&req).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    let body = fx("trace.json.gz");
    let mut req = format!(
        "POST /v1/traces HTTP/1.1\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend(&body);
    assert!(send(req).starts_with("HTTP/1.1 200"));

    let bad = b"POST /v1/traces HTTP/1.1\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\n\r\nnope";
    assert!(send(bad.to_vec()).starts_with("HTTP/1.1 400"));

    let br = b"POST /v1/traces HTTP/1.1\r\nContent-Encoding: br\r\nContent-Length: 0\r\n\r\n";
    assert!(send(br.to_vec()).starts_with("HTTP/1.1 415"));

    let rep = send(b"GET /report HTTP/1.1\r\n\r\n".to_vec());
    let v: serde_json::Value = serde_json::from_str(rep.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(v["total_calls"], 1);
    // 12000 * 3.00 / 1e6 + 800 * 15.00 / 1e6
    assert_eq!(v["total_cost_usd"], "0.048000");
}

#[test]
fn cli_reads_gzip_trace_file() {
    let dir = std::env::temp_dir().join(format!("llmprof-gz-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("p.csv");
    std::fs::write(
        &p,
        "model,input,output,cache_read,cache_write\nacme-large,3.00,15.00,0.30,3.75\n",
    )
    .unwrap();
    let t = format!(
        "{}/tests/fixtures/trace.json.gz",
        env!("CARGO_MANIFEST_DIR")
    );
    let out = Command::new(env!("CARGO_BIN_EXE_llmprof"))
        .args(["report", &t, "--prices", p.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["total_cost_usd"], "0.048000");
    let _ = std::fs::remove_dir_all(dir);
}
