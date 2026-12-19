# basemind

The context and communication layer for coding agents. One local server maps a
repository's code, documents and git history, and gives agents a shared channel to
coordinate — so they answer from structure and search instead of re-reading files.

## Current release: v0.40.1

[Download v0.40.1](https://github.com/jamon8888/hacienda-intelligence/releases/tag/v0.40.1) ·
[Repository](https://github.com/jamon8888/hacienda-intelligence) · [Documentation](https://basemind.ai)

Published from `main`. This is the latest non-prerelease release; all release
candidates and drafts were removed. The tag points at the verified build.

### Assets shipped

- CLI binaries: macOS (arm64, x86_64, Universal), Linux (x86_64, aarch64), Windows (x86_64).
- Three profiles: `full` (code, git, documents, memory, web, comms, shells),
  `hacienda` (documents, memory, code-search, NER, comms) and `hacienda-legal`
  (documents, memory, vault, NER, GraphRAG).
- Installers: Windows `setup.exe`, macOS `.dmg` (both profiles).
- `basemind_0.40.1_checksums.txt` — verify any asset with SHA-256 before use.

## What was done for this release

- **Fixed the failing CI release gates.** The plugin tests now pin a short
  `BASEMIND_COMMS_DIR`; the old setup derived a 118-byte Unix socket path from a
  temp `HOME`, past macOS's 103-byte limit. `plugin_skew` and `plugin_tool_skew`
  pass again on the Intel macOS leg.
- **Hardened the Windows installer smoke test.** It removes stale config templates
  before install (the installer uses `onlyifdoesntexist`), waits for the file,
  prints diagnostics on failure and reports the template's first lines.
- **Hardened macOS DMG packaging.** `hdiutil create` retries transient
  `Resource busy` failures before failing the release.
- **Cleaned up the release record.** 15 release candidates and 2 drafts were
  deleted; `v0.40.1` is the single latest release with 22 assets.
- **Updated the agent instructions.** `AGENTS.md` now describes the agentic CLI
  adapter surfaces and their canonical sources.

## What basemind provides

| Area | Tools / modes |
| --- | --- |
| Code | `outline`, `symbols`, `grep`, `files`, `find`, `definition`, `references`, `callers`, `implementations`, `dependents`, `expand`, `semantic` |
| Code graph | `calls`, `neighbors`, `path`, `subgraph`, `communities`, `entities`, `map`, `rag`, `export`, `display`, `open` |
| Git | `status`, `recent`, `touching`, `by-path`, `churn`, `diff`, `blame`, `symbol-history`, `search` |
| Documents & memory | `put`, `get`, `list`, `search`, `documents`, `mine`, `proposals`, `accept`, `reject`, `audit` |
| Vault | `encrypt`, `decrypt`, `find`, `forget`, `inspect` |
| Web | `scrape`, `crawl`, `map` |
| Agent coordination | `register`, `thread-start`, `post`, `inbox`, `message`, `ack`, `wait`, `cleanup`, `status` |
| Agent shells | `spawn`, `send`, `capture`, `kill`, `list`, `broadcast` |
| Admin | `status`, `rescan`, `cache`, `telemetry`, `compress`, `delta`, `checkpoint`, `waste` |

The same capabilities are available over MCP (`basemind serve`) and through the CLI.

## Install and start

Download an archive from the [release page](https://github.com/jamon8888/hacienda-intelligence/releases/tag/v0.40.1)
for your OS and CPU, unpack it and put `basemind` on your `PATH`. The plugin
installers for Claude Code, Codex and the other harnesses are described in the
[full documentation](https://basemind.ai).

From a repository root:

```sh
basemind init          # write basemind.toml and select capabilities
basemind scan          # build the index
basemind code symbols parseQuery
basemind code references processFile
basemind git blame src/main.rs
basemind docs search "docket 2024-123"   # search indexed documents (PDF/Office/email/…)
```

For MCP clients, register the stdio server:

```json
{
  "mcpServers": {
    "basemind": { "command": "basemind", "args": ["serve"] }
  }
}
```

Set `BASEMIND_BIN=/path/to/basemind` to make the plugin launcher use a local build.

## Configuration and references

- Repository config: `basemind.toml` at the repo root; generated scaffold via `basemind init`.
- Full schema: `schema/basemind-config-v1.schema.json`.
- Architecture: `docs/ARCHITECTURE.md`.
- Development and feature gates: `docs/agents/README.md`, `docs/agents/features.md`.
- Release runbook: `docs/agents/release.md`.

## License

MIT — see [LICENSE](LICENSE).
