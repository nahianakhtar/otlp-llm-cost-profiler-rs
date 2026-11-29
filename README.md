# llmprof

**Author:** **NAHIAN AKHTAR** · Senior AI Systems & QA Automation Engineer (New York, NY) · [nahianakhtar.github.io](https://nahianakhtar.github.io/)

Find out what your LLM calls actually cost and how slow they really are, straight from the
OpenTelemetry traces you already emit.

`llmprof` reads OpenTelemetry GenAI spans, prices every call with exact integer math, and
reports per model spend, p50/p95/p99 latency, time to first chunk, decode speed and prompt
cache hit ratio. It can also fail a CI job when a test run spends more than you allow or gets
slower than your latency budget.

One static binary, one dependency (`serde_json`), no network access, no account.

**Try it in the browser first:** the [live demo](https://nahianakhtar.github.io/demos/llm-cost-profiler/) runs the same math on sample or pasted traces, entirely on your machine.

```
model                         calls        input       output   cache       cost_usd    p50_ms    p95_ms  ttfc_p95
acme-large                       20        20190         2000   49.5%       0.063570      10.1      10.2       4.0

total calls 20   total cost $0.063570
```

## Why

Provider dashboards show a monthly bill. They do not tell you which feature, test suite or
prompt change moved it, and they rarely show tail latency next to cost. Your traces already
hold that answer. The OpenTelemetry GenAI conventions put token counts, cache reads and time
to first chunk on every model span; `llmprof` turns those spans into numbers you can act on.

Money is never stored as a float. Prices are integer micro dollars per million tokens and
each call's cost is an integer count of picodollars, so a total across a million calls is
exact to the last digit.

## Install

Download a prebuilt binary for Linux, Windows or macOS from
[Releases](https://github.com/nahianakhtar/otlp-llm-cost-profiler-rs/releases) and check it
against the `.sha256` file next to it. Or build from source:

```bash
cargo install --git https://github.com/nahianakhtar/otlp-llm-cost-profiler-rs
```

## Use it

### 1. Write a price file

```csv
model,input,output,cache_read,cache_write
example-large-model,3.00,15.00,0.30,3.75
example-small-*,0.25,1.25,0.025,0.3125
```

Values are USD per one million tokens. A trailing `*` matches by prefix and the longest
prefix wins. The tool ships no built in prices on purpose: list prices change, and a stale
number in a cost report is worse than an honest "unpriced". Copy `prices.example.csv` and
fill in your vendor's current rates.

### 2a. Profile a trace file

```bash
llmprof report traces.json --prices prices.csv
llmprof report traces.json --prices prices.csv --json > report.json
llmprof report traces.json --prices prices.csv --csv  > report.csv
```

Accepted inputs: OTLP JSON, JSON lines as written by the Collector `file` exporter, and raw
OTLP protobuf request bodies, each optionally gzip compressed (`traces.json.gz` works as is).
Pass `-` to read standard input.

### 2b. Or receive spans live

```bash
llmprof serve --prices prices.csv          # listens on 127.0.0.1:4318
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4318/v1/traces
# run your app or test suite, then
curl -s http://127.0.0.1:4318/report       # JSON
curl -s http://127.0.0.1:4318/report.csv   # CSV
curl -s -X POST http://127.0.0.1:4318/reset
```

Both `application/x-protobuf` and `application/json` bodies work, so the stock Python,
Node, Go and Java exporters can point at it without a Collector. Gzip compressed bodies
(`Content-Encoding: gzip`, as sent when exporter compression is on) are decoded, so no
setting is needed. The receiver binds to
loopback only unless you pass `--allow-remote`.

### Split cost by feature, agent or operation

Per model totals do not tell you which feature is driving spend. Tag your spans with any attribute
(for example `app.feature`) and group by it:

```bash
llmprof report traces.json --prices prices.csv --group-by app.feature
llmprof report traces.json --prices prices.csv --group-by gen_ai.operation.name
llmprof report traces.json --prices prices.csv --group-by span.name --csv
```

Every row gains a group column. Calls without the attribute land in a `(none)` row, so the rows
always add up to the ungrouped total.

### 3. Gate CI on spend and latency

```bash
llmprof report traces.json --prices prices.csv --max-cost-usd 2.50 --max-p95-ms 4000
```

| exit code | meaning |
|---|---|
| 0 | within budget |
| 1 | usage or input error |
| 3 | total cost above `--max-cost-usd` |
| 4 | worst model p95 above `--max-p95-ms` |

A pull request that doubles the prompt size or turns off prompt caching now fails the build
instead of showing up on next month's invoice.

## What it reads

| Attribute | Used for |
|---|---|
| `gen_ai.provider.name` (or older `gen_ai.system`) | grouping |
| `gen_ai.response.model`, then `gen_ai.request.model` | grouping and price lookup |
| `gen_ai.usage.input_tokens` (or `prompt_tokens`) | input cost |
| `gen_ai.usage.output_tokens` (or `completion_tokens`) | output cost, decode speed |
| `gen_ai.usage.cache_read.input_tokens` | cache cost, cache hit ratio |
| `gen_ai.usage.cache_creation.input_tokens` | cache write cost |
| `gen_ai.usage.reasoning.output_tokens` | reported separately |
| `gen_ai.response.time_to_first_chunk` | TTFC quantiles, decode speed |
| span start and end time | latency quantiles |
| span status `ERROR` | error count |

Per the conventions, cache read and cache write tokens are already included in
`input_tokens`, so they are subtracted before the plain input rate is applied. Spans without
a model name and a token count are ignored, so tool calls, database spans and HTTP spans in
the same trace do no harm.

Quantiles use the nearest rank method on the full sorted sample. No sketches, no
approximation.

## How it is tested

* JSON and protobuf decoding of the same spans must produce identical calls.
* Hand checked cost cases, including cached tokens, plus a 100,000 call sum with zero drift.
* Every truncation point of a valid protobuf body is fed to the decoder; it must return an
  error, never panic.
* The CLI budget gates are checked for the right exit codes.
* The live receiver is exercised over real sockets with protobuf, JSON, gzip, a corrupt gzip body and an unsupported encoding.
* The gzip decoder is checked against stored, fixed and dynamic Huffman blocks written by Python, and every truncation of a valid stream must return an error, never panic.
* CI sends spans through the official OpenTelemetry Python exporter and compares the
  reported cost with a hand calculation.

```bash
cargo test
```

## Limits

* Only gzip compression is supported. Other `Content-Encoding` values get HTTP 415, and a
  body that expands past 128 MiB is rejected.
* The receiver keeps calls in memory. It is meant for a test run or a debugging session,
  not as a long term store.
* Cost is only as accurate as your price file.

## Need help with this in production?

I build and audit LLM observability, cost control and latency work for teams running models
in production. The issues tab is open for bugs and feature requests.

## License

MIT
