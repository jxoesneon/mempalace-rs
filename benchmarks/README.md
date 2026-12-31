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
| AAAK Compression   | ~7782 ops/sec     | 128 µs  |
| Entity Detection   | ~410742 ops/sec   | 2 µs    |
| Token Counting     | ~7025635 ops/sec  | 142 ns  |
| Compression Stats  | ~2304307 ops/sec  | 434 ns  |
<!-- BENCH_TABLE_END -->

**Binary Size**: 7.9 MB (release build)
**Cold Start**: ~300 ms
**Memory Usage**: ~50 MB baseline

## Synthetic validation suites

RULER, StructMemEval, BABILong, and BEAM are local synthetic regression suites. They are useful for detecting implementation regressions, but they are not independent real-world accuracy benchmarks. In particular, the current BEAM implementation uses `MockJudge`, so its score must not be presented as externally validated quality.

<!-- GOLD_STANDARD_START -->
| Benchmark | Score | Metric | Latency |
|-----------|-------|--------|---------|
| **RULER     ** | 1.000 | nDCG       | 101.0 ms |
| **STRUCTMEM ** | 1.000 | Structural | 34.0 ms |
| **BABILONG  ** | 1.000 | Reasoning  | 44.0 ms |
| **BEAM      ** | 1.000 | Nugget     | 18.0 ms |
<!-- GOLD_STANDARD_END -->

The perfect scores above are synthetic smoke-test results, not evidence of full-dataset memory accuracy.

## Real-dataset smoke benchmark

A five-instance fixture copied verbatim (with only JSON formatting normalized) from the MIT-licensed `xiaowu0162/longmemeval-cleaned` dataset is committed at [`fixtures/longmemeval_s_smoke.json`](fixtures/longmemeval_s_smoke.json). It covers five LongMemEval question types and evaluates evidence-session retrieval using the real vector-storage path. No LLM judge is used.

Run it with:

```bash
mempalace benchmark longmemeval \
  --path benchmarks/fixtures/longmemeval_s_smoke.json \
  --mode raw \
  --output target/longmemeval-fixture-results.json
```

The command prints deterministic JSON containing fixture identity/hash, question count, R@5, R@10, nDCG@10, and per-question retrieved session ranks. Wall-clock timings are intentionally excluded from the emitted JSON so repeated runs are comparable.

This is a **smoke fixture, not full LongMemEval**. Do not compare its score with full 500-instance LongMemEval-S results.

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
