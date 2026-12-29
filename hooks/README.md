# MemPalace-rs hooks

This directory contains hook-related material for harness integrations. The canonical upstream-compatible runtime is the CLI command:

```bash
mempalace hook run --hook <name> --harness <harness>
```

It reads one JSON payload from stdin and writes one JSON object to stdout. Malformed stdin is treated as `{}` for known hooks so harnesses receive valid JSON.

## Supported hooks and harnesses

Hook names accepted by the Rust runtime:

- `session-start`
- `stop`
- `session-end`
- `precompact`

Harness spellings accepted by the Rust runtime:

- `claude-code` (or `claude`)
- `codex`
- `cursor`
- `dsh`
- `gemini`
- `generic`

Unknown hook names or harnesses exit nonzero before emitting contract JSON.

## Actual runtime behavior

The runtime is synchronous and local-only. It does not perform network or model work in stop-class hooks.

- `session-start`: currently emits `{}`.
- `session-end`: clears the per-session save marker and emits `{}`.
- `precompact`: currently emits `{}`.
- `stop`: reads `session_id`/`sessionId`, `transcript_path`/`transcriptPath`, and `stop_hook_active`/`stopHookActive` from either the payload root or a nested `payload` object. It counts human messages in Claude/Codex-style JSONL transcripts, excluding command messages. A checkpoint is due every 15 new human messages.

When a checkpoint is due:

- with the default `silent_save: true` hook setting, stdout contains a `systemMessage` such as `checkpoint due — N messages ready to weave into the palace`;
- with `silent_save: false`, stdout contains a blocking harness decision and reason;
- `MEMPALACE_HOOKS_AUTO_SAVE` or `hooks.auto_save` in `config.json` can disable checkpointing;
- state markers are stored under `<config-dir>/hook_state/`.

Important limitation: the current Rust hook runtime records checkpoint state and emits the harness response. It does **not** yet perform all upstream diary compression and transcript-mining side effects. Do not describe it as a complete automatic memory-ingestion pipeline.

## Plugin installation surface

The upstream-compatible plugin files live outside this top-level directory:

- `.claude-plugin/hooks/` — Claude Code hook wrappers and `hooks.json`
- `.codex-plugin/hooks/` — Codex hook wrappers
- `hooks/cursor/` — opt-in Cursor installer and Cursor-specific documentation

Those wrappers call `mempalace hook run` through `mempal_hook_run.sh`. The resolver uses, in order:

1. `$MEMPAL_PYTHON` when it can import the Python upstream module,
2. `mempalace` on `PATH`,
3. `python3` or `python` when it can import the Python upstream module.

This resolver behavior comes from the upstream Python packaging surface. In the Rust repository, installing the Rust binary as `mempalace`/`mempalace-rs` is the relevant path; Python fallback compatibility exists because the plugin files are byte-copied from upstream.

The shared wrapper prints `{}` and exits zero when no runnable MemPalace is found, unless launched with `--on-missing=error`; the Codex wrapper uses that stricter mode.

## Files in this top-level directory

`mempal_precompact_hook.sh` and `mempal_save_hook.sh` are legacy development examples, not the canonical upstream plugin implementation. In particular, do not copy them into a harness expecting upstream behavior without reviewing them: the maintained integration path is the plugin wrapper plus `mempalace hook run` described above.

## Manual smoke test

```bash
printf '%s' '{"session_id":"manual","transcript_path":"","stop_hook_active":false}' \
  | mempalace hook run --hook stop --harness claude-code
```

Expected output is a JSON object, normally `{}` when no checkpoint is due.

## Security notes

- Hooks run with the invoking user's permissions.
- Hook payloads can include transcript paths and session identifiers; do not log them unnecessarily.
- Do not capture secrets, access tokens, or sensitive file contents in hook output.
- Review harness plugin settings before enabling hooks in a repository you do not control.
