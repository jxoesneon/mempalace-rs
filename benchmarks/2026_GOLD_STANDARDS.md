# Synthetic benchmark suites — scope and limitations

This repository contains local synthetic regression suites named RULER, StructMemEval, BABILong, and BEAM. They are useful smoke tests for retrieval and organization logic, but the previous description of them as a replacement for LongMemEval/LoCoMo and as anti-fraud “gold standard” validation was overstated.

## What these suites are

| Suite | Implementation reality | Appropriate use |
| --- | --- | --- |
| RULER | Locally generated needle/aggregation cases | Regression-test retrieval ranking and aggregation behavior |
| StructMemEval | Locally generated hierarchical/state/ledger cases | Regression-test organizational memory behavior |
| BABILong | Locally generated long-context reasoning cases | Regression-test scaling behavior; not an independent replication of the published benchmark |
| BEAM | Local agentic-memory scenarios scored by `MockJudge` | Exercise data flow and output shape only; not a validated quality score |

## What they are not

- They are not independent external evaluations.
- They are not evidence of full-dataset accuracy.
- They do not prove multi-hop reasoning quality in real user data.
- The perfect scores previously shown in this file must not be interpreted as real-world benchmark performance.
- BEAM results are especially weak evidence because `MockJudge` is deterministic test scaffolding rather than a real evaluator.

## Real-dataset smoke fixture

A small LongMemEval-derived fixture is now committed at `fixtures/longmemeval_s_smoke.json`. It uses real dataset instances and the real vector-storage retrieval path, with no LLM judge. It emits deterministic JSON with fixture hash, R@5, R@10, nDCG@10, and per-question ranks.

That fixture contains only five instances. It is a CI smoke regression suite, not full LongMemEval-S. Full-dataset evaluation remains future work and should be run outside the normal PR gate with the exact dataset revision, model, indexing mode, command, and raw output published alongside the score.

## Reporting rules

Any benchmark table in this repository must identify:

1. dataset and revision or fixture hash,
2. instance count,
3. retrieval/indexing mode,
4. embedding model,
5. whether scoring used a real judge, no judge, or `MockJudge`,
6. commit and command used to produce the result.

Missing any of those details, a number is a development signal rather than a publishable benchmark claim.
