# Benchmark fixtures

`longmemeval_s_smoke.json` is a five-instance smoke split copied verbatim (with only JSON formatting normalized) from the MIT-licensed `xiaowu0162/longmemeval-cleaned` Hugging Face dataset (`longmemeval_s_cleaned.json`, upstream revision `98d7416c24c778c2fee6e6f3006e7a073259d48f`). The upstream MIT license text is included in `LICENSE.longmemeval`. The selected instances cover `single-session-user`, `multi-session`, `temporal-reasoning`, `knowledge-update`, and `single-session-assistant` question types.

This is a deterministic CI smoke fixture, not a replacement for the full 500-instance LongMemEval-S benchmark. Scores on five instances are high-variance and must not be reported as full-dataset accuracy.
