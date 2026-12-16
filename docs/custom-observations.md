# Custom observations in the source candidate

A publisher sends observations to a dedicated Reader. It receives no trading credentials, balance authority or placement channel through this protocol. The Reader stamps receipt and availability, writes the existing raw archive and can forward typed observations to a configured Service. A custom source has no executable book.

## Minimal recording

Save this configuration in a fresh test directory.

```json
{
  "feed_mode":"custom", "venue":"custom", "instrument":"weather",
  "timeline":"capture", "interval_ms":0, "raw_dir":"raw", "ready_file":"ready.json",
  "source_generation":1, "start_sequence":1,
  "custom_source":{
    "alias":"station", "product":"SPOT", "freshness_ns":30000000000,
    "archive_only":true, "fields":{"confidence":"decimal","open":"boolean"}
  }
}
```

Here product identifies a reference domain. The source cannot become an execution market. Run the following with tools/research on the Python import path and pipe its binary stdout directly to `myrmeon-reader --config source.json`. Use a binary pipe such as Python subprocess stdin to avoid shell encoding conversions.

```python
from myrmeon_source import Publisher
p = Publisher({"confidence": "decimal", "open": "boolean"})
p.publish({"confidence": "0.75", "open": True})
```

Rust callers can use `myrmeon_runtime::custom_source::Publisher::new(writer, 1)` then `publish(None, &fields)` with the typed keys shown below. An optional numeric loopback `publisher_addr` inside custom_source makes the Reader connect to a local publisher instead of using stdin. Only use trusted local publishers. Loopback by itself does not authenticate a publisher.

## Binding and time

Before starting any process, pipe the following six required fields as a UTF-8 JSON object to `myrmeon-reader --custom-binding` on stdin.

```json
{
  "instrument":"weather","authorized_scope":"data:controlled:read",
  "alias":"station","product":"SPOT","freshness_ns":30000000000,
  "fields":{"confidence":"decimal","open":"boolean"}
}
```

The command prints one `myrmeon-source-binding/1` object to stdout, including its schema digest, channel `CUSTOM`, venue `custom` and zero depth. It validates the declaration without connecting to a Service, starting capture or granting access. Invalid input returns a nonzero status and a diagnostic on stderr. Include the complete result in the strategy's `source_bindings`. A running Reader publishes the same binding in ready.json. Use positive `freshness_ns` to reuse observations across independent book events. Zero restricts a value to its current decision step. A numeric operand looks like this.

```json
{"kind":"RAW_FIELD","alias":"station","field":"custom.decimal.confidence"}
```

Each wire record uses schema `myrmeon-custom-observation/1`, positive sequence, occurred_at_ns (integer or null) and fields. Keys have the form `custom.TYPE.NAME`. The canonical JSON encoding uses integers and quoted decimals. Only decimal, integer and boolean project to numeric operands. Timestamp_ns, string, decimal_array and json are preserved in the archive as typed data. Use lowercase type names. Capacity is 64 fields and 65536 bytes of canonical field data per observation.

Use a new generation after reconnecting. A sequence break or duplicate terminates the stream with a gap. Malformed or incomplete input fails the capture. Set a positive limit when a known count is required. Check reader-report.json and raw-quality.json before using a segment. A clean EOF proves only the recorded prefix. No historical values are inferred.

For replay use the native NORMALIZED_MARKET_EVENT_JSONL adapter with the recorded .jsonl.zst, binding, provenance `custom-reader/1` and rules_version `myrmeon-custom-observation/1`. Keep the book and observation timelines aligned to their original availability times.

For Paper, keep the execution book on its own Reader. Add a separate entry under the Service's `market_sources`, alongside its existing execution sources.

```json
{"venue":"custom","instrument":"weather","product":"SPOT","channels":["CUSTOM"],"authorized_scope":"data:controlled:read"}
```

Set `custom_source.archive_only` to false and provide the usual local Reader connection settings (`service_addr`, `boot_file`, `token`), matching timeline and authorized scope. Give the Worker the matching binding. Keep connection settings out of publisher scripts and observation payloads.

## Checks

MCP exposes the declaration in `get_strategy_language` and `list_market_sources`.
Pass an array of up to 16 six-field declarations as `custom_sources` to
`compose_strategy` alongside the regular book binding. The Reader validates
and hashes each declaration. Use a matching dataset for every Replay input.

For a supervised Paper lane, register a component named `reader_<alias>`
in supervisor.json with the same program as reader, a separate config, a
distinct ready file, archive directory and log. Set publisher_addr to a numeric
loopback host and port. Start the publisher before the lane. Supervisor starts
these Readers before the execution feed and Worker. A supplemental Reader exit
blocks the lane status. After loss of continuity, reconcile the archive and
start a new generation. Do not automatically restart a publisher at sequence one.
For the primary Reader and Worker, the existing bounded auto_restart policy
still checks configuration, STOP and dependencies. The Worker owns the
strategy subprocess. A restart never grants permission to resend an unknown order.
Use `--supervised` with check_custom_paper.py to exercise the TCP path.
For external strategies add `--python` or `--rust-process PATH_TO_INVENTORY_TARGET_EXE`.
Without `--supervised` the test also checks archive parity, rejection-free
decisions and the absence of orders when the custom observations expire.

Run `python -B tools/check_custom_source.py PATH_TO_READER` from the checkout. From native, run `cargo test -p myrmeon-core -p myrmeon-runtime --lib --features interval,polymarket-native custom_` with MYRMEON_TEST_PYTHON pointing at an absolute test interpreter for the callback test.

Run `python -B tools/check_custom_paper.py --bin-dir PATH_TO_NATIVE_BINS --pg-bin PATH_TO_POSTGRES_BIN` with the repository test dependencies. The test creates a temporary loopback PostgreSQL cluster and runs a Journal, simulated venue, Service, Worker and two Readers. It checks the Worker trace and compares synthetic Paper fills and fees against Replay using the custom archive and synthetic book snapshots aligned to the recorded delta times. No real venue or account is involved.
