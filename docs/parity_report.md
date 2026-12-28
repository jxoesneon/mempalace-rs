# MemPalace-rs parity report — honest current state

**Audit date:** 2026-12-28
**Rust baseline:** `jxoesneon/mempalace-rs` `main` at `d7d3880` (PRs #25–#38 merged), plus the benchmark/packaging changes in the pull request containing this report
**Upstream baseline:** `MemPalace/mempalace` `develop` v3.13.0 reference commit `8815db8`

## Verdict

`mempalace-rs` is **not at full upstream parity**. The previous version of this report claimed “100% functional parity”; that claim was false. The accurate current state is:

- The Rust port has a substantial local-first core: unified storage paths, project/conversation ingestion, vector + FTS5/BM25 + hybrid retrieval, a broad stdio MCP server, a lightweight three-tool MCP server, daemon queueing, remote authenticated MCP serving, coordination/event replication, plugin assets, i18n, update planning, backups, tunnels, hallways, and maintenance commands.
- Several upstream behaviors remain missing, simplified, or intentionally different. The largest gaps are alternative vector backends and their configuration surface, exact list-scoped `include_ignored` semantics, some daemon lock-contention behavior, full hook side effects, upstream update scheduling hooks, LLM-backed naming behavior, and the absence of tokenless/insecure serve compatibility modes.
- Benchmark evidence is still limited. RULER/StructMemEval/BABILong are synthetic local generators and BEAM currently uses a `MockJudge`. This PR adds a real LongMemEval-derived five-instance smoke fixture with deterministic JSON output, but that is **not** a full 500-instance benchmark result and must not be marketed as one.

## Evidence method

This report was compiled from the actual merged Rust source and the explicit deviation notes in merged PRs #25–#38. It is a feature/behavior inventory, not a claim of byte-for-byte behavioral equivalence. “Implemented” means the Rust tree contains a real implementation with tests or acceptance coverage; it does not mean every edge case is identical to upstream.

## Feature inventory

| Area | Current Rust state | Parity status | Evidence / caveats |
| --- | --- | --- | --- |
| Local-first default | Implemented | ✅ | No external API is required for normal mining/search/storage. External LLM/OpenAI-compatible embedding behavior is opt-in. |
| Unified palace paths | Implemented | ✅ | `MempalaceConfig` resolves palace, vector DB/index, knowledge DB, config and diary paths consistently; upstream real-install-aware XDG precedence is implemented. |
| Vector storage | Implemented | ✅ / divergence | Embedded SQLite + USearch HNSW replaces upstream ChromaDB for the default Rust engine. This is local and fast, but not backend-identical. |
| FTS5/BM25 lexical search | Implemented | ✅ / extension | Added in PR #32 with upstream-compatible search flags and MCP arguments. |
| Hybrid retrieval | Implemented | ✅ / deviation | Union deduplication is by Rust memory row id, not upstream `(drawer_id, chunk_index)` because Rust memories are row-oriented rather than chunk-oriented. |
| Temporal/date filtering | Implemented | ⚠️ deviation | ISO bounds are parsed to epoch seconds and compared with integer `valid_from`; upstream inclusive-`since` / exclusive-`before` semantics are mirrored within that model. |
| Embedding configuration | Partially implemented | ⚠️ | Aliases `minilm` and `embeddinggemma`, fastembed model names, dimension validation, cache directories, and OpenAI-compatible offline resolution exist. Backend selection (`MEMPALACE_BACKEND`, Qdrant/Milvus/PgVector settings) and EmbeddingGemma2-specific settings remain missing. |
| Project mining | Implemented | ✅ | Project scanning, `.gitignore` handling, mtime skipping, normalization and extraction are wired. |
| Conversation ingestion | Implemented | ✅ | Claude/Codex/Gemini/ChatGPT-style fixture coverage exists; noisy transcript normalization and general extraction are wired. |
| `include_ignored` | Partially implemented | ⚠️ deviation | CLI/MCP handling maps to the existing boolean Rust miner behavior; upstream exact list-scoped path semantics are not fully implemented. |
| AAAK compression/dialect | Implemented | ✅ / extension | Rust implements AAAK 3.2-style compression surfaces. Exact compression output is not claimed to be byte-identical to Python AAAK 3.1. |
| Entity extraction and registry | Implemented | ✅ | Local deterministic extraction/registry exists. |
| Knowledge graph | Implemented | ✅ | KG add/query/supersede/invalidate/stats/timeline/provenance surfaces exist in MCP and CLI. |
| Diary | Implemented | ✅ | Diary read/write tools and storage exist. Hook-driven compression/mining side effects remain incomplete; see hooks row. |
| Wings/rooms/hallways | Implemented | ✅ / deviation | Wing split, room proposal/application, hallway build/list/delete exist. Upstream LLM-backed room/predicate naming is represented by deterministic local heuristics. |
| Tunnels | Implemented | ⚠️ intentional divergence | Persistent explicit tunnels exist, but Rust stores them in SQLite rather than upstream `tunnels.json`. |
| Full stdio MCP server | Substantially implemented | ✅ / partial | Protocol negotiation, core tools, drawer CRUD/bulk/delete-by-source, search, duplicate check, checkpoint, diary aliases, KG tools, tunnels/hallways, mine/sync/hook settings, memories-filed-away, and coordination tools are present. Exact edge-case parity is still not proven across every upstream tool. |
| Lightweight MCP server | Implemented | ✅ / partial | `mempalace-light-mcp` exposes `palace_query`, `palace_exec`, and `palace_coordinate` with a ported PQL/parser surface. Some unsupported schema-advertised query targets return upstream-style unknown-target errors. |
| Daemon queue | Implemented | ⚠️ deviation | `daemon start/stop/status/jobs/wait` uses an authenticated loopback HTTP queue with SQLite persistence, recovery, dead-lettering and pruning. Upstream peer-writer deferral cooldown/cancellation machinery is not yet ported. |
| Remote HTTP/TLS MCP serving | Implemented | ⚠️ deviation | `serve` implements `/mcp`, `/mcp/light`, health/status, bearer auth, loopback Host pinning, Origin/media-type checks, read-only refusals, optional TLS and SSE logstream. Bearer authentication is mandatory; upstream tokenless `--no-token`/`--allow-insecure` escape hatches and listener-proof server-registry handshake are absent. |
| Mesh coordination / logstream | Implemented initial surface | ⚠️ | RFC 003/004-style event append/list/wait/ack, task creation, artifacts, patch submit, mesh peers, WAL SQLite storage, HLCs, pull-based `/sync/*`, and SSE live events exist. This is newly merged and should be treated as early implementation rather than production-proven parity. |
| Harness plugin assets | Implemented | ✅ | `.claude-plugin`, `.codex-plugin`, `.cursor-plugin`, `.agents` marketplace data, commands, skills, rules, `.mcp.json`, and opt-in Cursor installer were copied byte-for-byte from upstream in PR #36. |
| Hook runtime | Partially implemented | ⚠️ deviation | Synchronous JSON hook contract, harness normalization, transcript counting, state markers, interval accounting and checkpoint/block responses exist. Full upstream diary compression and mining side effects are not yet ported. |
| Rules/instructions | Implemented | ✅ | `mempalace rules`, instruction templates, full/light substitutions and canonical markers are ported. |
| Update awareness | Implemented | ⚠️ deviation | `update configure/check/plan` implements explicit-consent cached release checks and plan-only upgrades. MCP-server update scheduling hooks are not ported; state uses the Rust config directory rather than a separate upstream state-home abstraction. |
| i18n | Implemented | ✅ / partial | `MEMPALACE_LANG` is honored and upstream locale assets are present for the ported core CLI strings. Not every long-tail string in every Rust-only surface is guaranteed localized. |
| Backup/export/repair/integrity/sync | Implemented | ✅ | Backup create/list/restore/prune, export, repair, repair-status, integrity-check, and orphan sync are wired. |
| CLI parity | Substantially implemented | ✅ / partial | Init/mine/search/wake-up/compress/split/status plus maintenance surfaces are wired. Some upstream modules remain outside or simplified; see the deviation list below. |
| Benchmarks | Partially implemented | ⚠️ | Synthetic gold-standard benchmarks exist; BEAM uses `MockJudge`. This PR adds a real LongMemEval-derived fixture harness and JSON output, but not full benchmark coverage. |
| Packaging | Partially implemented | ⚠️ | crates.io publishing existed. This PR adds a multi-stage Dockerfile and an additive release checksum workflow modeled on upstream behavior; they require CI validation. |
| Read-only web explorer | Missing | ❌ | No `serve --ui` explorer exists. The optional P2 UI slice was skipped because `serve` is owned by another parallel slot and adding UI would expand scope/risk. |

## Explicit remaining deviations and missing items

1. **Alternative vector backends are not implemented.** Upstream backend selection and backend-specific environment groups (`MEMPALACE_BACKEND`, `MEMPALACE_QDRANT_*`, `MEMPALACE_MILVUS_*`, `MEMPALACE_PGVECTOR_*`) remain absent.
2. **EmbeddingGemma2-specific settings are not implemented.** The current configurable embedder work covers fastembed aliases/models and OpenAI-compatible resolution, not the full upstream embedding matrix.
3. **`include_ignored` is semantically narrowed.** Rust currently maps it to a boolean miner behavior rather than upstream's exact list-scoped inclusion semantics.
4. **Storage shape differs.** Rust memories are row-oriented, while upstream retrieval/deduplication is chunk-oriented. This affects hybrid union identity and exact result shapes.
5. **Timestamp storage differs.** Rust uses integer `valid_from` as the primary filed/created time. Date/datetime filters are adapted rather than stored in the same representation as upstream.
6. **Tunnel persistence differs intentionally.** Rust uses a SQLite `tunnels` table; upstream uses `tunnels.json`.
7. **LLM-backed naming is approximated.** Room/predicate naming uses deterministic local heuristics. Generated plans remain reviewable and require explicit application.
8. **Serve authentication is stricter.** Rust requires bearer authentication and does not port upstream's tokenless/insecure escape hatches or listener-proof registry handshake.
9. **Daemon contention behavior is simplified.** Durable queue execution, crash recovery and dead-lettering exist, but upstream peer-writer deferral cooldown/cancellation machinery does not.
10. **Hook side effects are incomplete.** The runtime implements the fast synchronous hook contract and checkpoint decisions/messages, but not upstream's full diary compression and mining side effects.
11. **Update scheduling hooks are missing.** Update configure/check/plan exists; upstream MCP-server update scheduling integration does not.
12. **Status rendering differs.** Rust retains a line-oriented status summary rather than upstream's wing/room histogram.
13. **Some light-server query targets remain unsupported.** They return upstream-style `Unknown palace_query target` payloads rather than full implementations.
14. **Benchmark claims remain limited.** Synthetic scores in `benchmarks/README.md` are not evidence of full real-world memory accuracy. The LongMemEval smoke fixture added here is real data but only five instances.
15. **No read-only serve UI.** `serve --ui` is absent and intentionally skipped in this P2 slice.

## Benchmark interpretation policy

- Do not publish R@5, nDCG, or “gold standard” numbers without naming the exact dataset, fixture size, commit, model, indexing mode, and whether a judge was real or mocked.
- The committed LongMemEval fixture is a smoke regression suite. A perfect or failing score on it is not directly comparable to full LongMemEval-S results.
- A full-dataset benchmark remains future work and should be run outside the normal PR gate because of runtime and dataset-size constraints.

## Bottom line

The Rust implementation is useful and much broader than the stale report implied, but it is a **partial upstream port with documented design divergences**, not a finished drop-in replacement. The remaining work should be prioritized in this order: real benchmark coverage, backend/configuration parity, exact miner inclusion semantics, hook side effects, daemon contention parity, and edge-case MCP behavior verification.
