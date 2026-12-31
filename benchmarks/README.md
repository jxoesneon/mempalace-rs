# MemPalace-rs Benchmarks

Performance benchmarks for the Rust port of MemPalace.

## Micro-Benchmarks (Core Operations)

Run micro-benchmarks directly:

```bash
cargo bench
```

### Results (Apple Silicon M4, 16GB RAM)

<!-- BENCH_TABLE_START -->
| Operation          | Throughput        | Latency |
|--------------------|-------------------|---------|
| AAAK Compression   | ~6553 ops/sec     | 153 µs  |
| Entity Detection   | ~388546 ops/sec   | 3 µs    |
| Token Counting     | ~5513284 ops/sec  | 181 ns  |
| Compression Stats  | ~2357761 ops/sec  | 424 ns  |
<!-- BENCH_TABLE_END -->

**Binary Size**: 7.9 MB (release build)
**Cold Start**: ~300 ms
**Memory Usage**: ~50 MB baseline

## Synthetic validation suites

RULER, StructMemEval, BABILong, and BEAM are local synthetic regression suites. They are useful for detecting implementation regressions, but they are not independent real-world accuracy benchmarks. In particular, the current BEAM implementation uses `MockJudge`, so its score must not be presented as externally validated quality.

<!-- GOLD_STANDARD_START -->
| Benchmark | Score | Metric | Latency |
|-----------|-------|--------|---------|
| **RULER     ** | 1.000 | nDCG       | 141.0 ms |
| **STRUCTMEM ** | 1.000 | Structural | 34.0 ms |
| **BABILONG  ** | 1.000 | Reasoning  | 48.0 ms |
| **BEAM      ** | 1.000 | Nugget     | 26.0 ms |
<!-- GOLD_STANDARD_END -->

The perfect scores above are synthetic smoke-test results, not evidence of full-dataset memory accuracy.

## Real-dataset LongMemEval retrieval benchmark

The retrieval harness follows upstream `benchmarks/longmemeval_bench.py` raw-session methodology:

- one document per haystack session;
- user-role turns only, joined with newlines (assistant turns are excluded in `raw` mode);
- session-level **recall-any** at ranks 5 and 10 (upstream's headline R@5/R@10), plus recall-all for multi-evidence questions;
- corpus-normalized nDCG@10, where the ideal ranking is computed over the full session corpus;
- no LLM judge, no reranker, and no `MockJudge` involvement.

Two deterministic real-data fixtures are committed:

| Fixture | Questions | Upstream ratio | Purpose |
| --- | ---: | ---: | --- |
| `fixtures/longmemeval_s_smoke.json` | 5 | 1% | fast duplicate-run determinism regression |
| `fixtures/longmemeval_s_dev50.json.gz` | 50 | 10% | CI-scale stratified real retrieval evidence |

The dev-50 fixture is not a random ad-hoc subset. It is the exact 50-question `dev` side of upstream's deterministic `seed=42` 50/450 split at reference commit `8815db8` (`benchmarks/lme_split_50_450.json` in the Python upstream), materialized from `longmemeval_s_cleaned.json` at Hugging Face revision `98d7416c24c778c2fee6e6f3006e7a073259d48f`. It contains 2,381 haystack sessions and all six LongMemEval question types: 18 multi-session, 9 knowledge-update, 9 temporal-reasoning, 7 single-session-user, 5 single-session-preference, and 2 single-session-assistant. Fixture hashes are pinned in `tests/longmemeval_fixture_test.rs`; the logical JSON SHA-256 is `1a3fe073301d541ca23ef76f7cd6791f03e44c0d10247ffa055a0daffdcc9bba`. `fixtures/build_longmemeval_dev50.py` reproduces the archive byte-for-byte from the full dataset and verifies both hashes.

Run the CI-scale benchmark with:

```bash
mempalace benchmark longmemeval \
  --path benchmarks/fixtures/longmemeval_s_dev50.json.gz \
  --mode raw \
  --output target/longmemeval-dev50-results.json
```

For bounded local debugging, `--limit N` selects the first N questions in the fixture's deterministic upstream-split order. Omit `--limit` for the complete input file. The harness has no hard-coded 50-question cap: pass the full downloaded `longmemeval_s_cleaned.json` to evaluate all 500 questions outside the normal CI gate.

The command prints deterministic JSON containing fixture identity/hash, embedding model and dimensions, evaluated/upstream question counts, honest scale ratio, corpus size, recall-any/all at ranks 5/10, nDCG@10, per-type breakdowns, and per-question retrieved session ranks. Wall-clock timings are intentionally excluded from the emitted JSON so repeated runs are byte-comparable. CI records runtime separately in `target/longmemeval-dev50.time` and uploads it with the result artifact.

The dev-50 score is still **not full LongMemEval**. It is a 10% upstream-split measurement and must always be reported as `50/500 (10%)`; never compare it directly with full 500-instance results without saying so.

Runtime evidence: on the Windows x64 development host used for this change, an unoptimized debug-build dev-50 invocation completed in **6m23.181s wall time** for 50 questions and 2,372 non-empty user-session documents. Hardware and ONNX Runtime builds vary, so this is evidence of scale rather than a guaranteed budget; the authoritative per-PR evidence is the GNU `time -v` artifact produced by CI.

## Performance notes

- Vector search and storage are local; there is no vector-service network I/O in the default path.
- SQLite metadata operations are normally small compared with embedding generation.
- Prior Python-vs-Rust speedup claims removed from this file were not backed by a reproducible committed benchmark harness. Re-add comparative numbers only with dataset, hardware, commit, command, and raw output.

## Running All Tests

```bash
# Run test suite
cargo test

# Run with timing
time cargo test

# Expected output:
# running 197 tests
# test result: ok. 197 passed; 0 failed; 0 ignored
```

## Contributing Benchmarks

Add new benchmarks to `benches/` directory:

```rust
use std::time::Instant;

fn bench_my_operation() {
    let iterations = 1000;
    let start = Instant::now();

    for _ in 0..iterations {
        // Your operation here
    }

    let duration = start.elapsed();
    println!("Avg time: {:?}", duration / iterations);
}
```
