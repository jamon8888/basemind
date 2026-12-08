# Agent instructions

Basemind is a Rust library and CLI providing code navigation, document retrieval,
git intelligence, memory, and agent coordination over MCP. This file is the shared
repository entry point for agentic CLIs working **on** the codebase (Codex, Claude
Code, OpenCode, Pi, and any harness that reads `AGENTS.md`). `CLAUDE.md` imports it.

It is not the product documentation for agents **using** Basemind: those instructions
ship as plugin skills, hooks and slash commands under `skills/`, `commands/`, `hooks/`
and the harness manifests at the repository root. Keep the two audiences separate.

## Start here

Read [the agent guide](docs/agents/README.md) when entering this codebase. Then load
the reference for the area being changed:

| Task | Reference |
| --- | --- |
| Locate modules or trace ownership | [Codebase map](docs/agents/codebase-map.md) |
| Understand runtime, indexing, persistence, or privacy | [Architecture](docs/ARCHITECTURE.md) |
| Find a capability, build gate, or implementation limitation | [Feature catalog](docs/agents/features.md) |
| Implement and validate a change | [Development workflow](docs/agents/development.md) |
| Change an agentic CLI adapter (Claude Code, Codex, Cursor, OpenCode, Pi, Hermes, Gemini, Kimi) or distribution | [Integrations](docs/agents/integrations.md) |
| Cut a release, or fix a failed publish run | [Release runbook](docs/agents/release.md) |

## Agentic CLI surfaces

Adapter work has a canonical source and generated copies. Edit the source, then
regenerate and verify; do not patch a mirrored file in isolation.

| Surface | Canonical source |
| --- | --- |
| Skills / slash commands / hooks | `skills/`, `commands/`, `hooks/` at the repo root |
| Claude Code / Codex / Cursor plugins | `.claude-plugin/`, `.codex-plugin/`, `.cursor-plugin/` + `scripts/mcp-launch.sh` |
| OpenCode / Pi | `opencode-plugin/basemind.js`, `.pi/extensions/basemind.ts`, root `package.json` |
| Hermes | `plugin/.ai-rulez/hermes/` (generates `plugin/.hermes/`) |
| Gemini / Kimi / agent-plugins | `gemini-extension.json`, `kimi.plugin.json`, root `plugin.json` / `mcp.json` |

Use `scripts/sync-plugin-skills.sh` (needs `ai-rulez`), then check
`.ai-rulez-generated.json` and the manifest smoke tests. The launcher
(`scripts/mcp-launch.sh`) resolves a published release and `basemind serve` relays
to the shared daemon; a checkout build is not what a harness normally runs. See
[Integrations](docs/agents/integrations.md) for the full contract.

## Repository conventions

- Read [CONTRIBUTING.md](CONTRIBUTING.md) and the relevant
  [.ai-rulez rules](.ai-rulez/rules/index.md) before changing code. Keep MCP shims
  thin, preserve bounded scan work and the code-map durability barrier, and test
  the feature set that contains the changed behavior.
- Use [GitHub Issues through `gh`](docs/agents/issue-tracker.md) for issues/specs.
  Use the five [canonical triage labels](docs/agents/triage-labels.md) as written.
- Follow the [domain documentation convention](docs/agents/domain.md): one root
  `GLOSSARY.md`, when present, and [ADRs](docs/adr/README.md). Read relevant ADRs;
  distinguish proposed decisions from implemented behavior.
- Keep shared guidance in `docs/agents/`; maintain the entry points as links.
  Configuration types, Cargo feature gates, router assembly, and tests are the
  authority when an older prose description disagrees with the code.
