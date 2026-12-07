---
description: Navigate large or unfamiliar codebases via the basemind MCP server — outlines, symbol search, reference/caller lookups, commit history, blame, and diffs without reading source files. Reach for it whenever the user asks "where is X defined", "what calls Y", "what changed recently in Z", or whenever you're about to grep or open many files to find structural information.
name: basemind
license: MIT
metadata:
    author: Goldziher
    repository: https://github.com/Goldziher/basemind
---

<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:473d28f8edbca9fcda593d595483e89df6e6ce930c06baa1800f1250cbca0812
Source-Hash: blake3:86b1dddde12465ac3b82c3af331190187470ddbcb38f184d76e1ff8ef8047e70
Schema-Version: v1
-->

# basemind — the indexed context layer

basemind is the context layer for this repository, served over MCP. It pre-indexes the repo into a
content-addressed blob store + Fjall inverted index (and, when enabled, a LanceDB vector store) so
structural, historical, and semantic questions resolve in milliseconds without reading whole files.

The MCP server exposes domain tools (`code`, `git`, `memory`, `admin`, and `agents`). Pass the
operation in each tool's required `mode` field; an unknown argument is rejected. The tools are
always loaded, so no tool search is needed.

## Capabilities

- **Code map across 300+ languages**: tree-sitter outlines, symbol search, call sites, callers,
  implementations, importers. It holds **code only**: markdown, JSON, YAML, TOML, XML, CSV, INI and
  similar files are documents, searched with `memory:documents`.
- **Text and meaning search over code**: `code:grep` (literal or regex) and `code:semantic`.
- **Git history**: log, blame, and diffs at symbol resolution.
- **Document search**: PDFs, Office, HTML, email, images (OCR, when the build has `documents-ocr`),
  markdown and config/data files, with cross-encoder reranking (`memory:documents`).
- **Shared memory**: per-repo notes that persist across sessions (`memory:put`, `memory:search`).

## Dedicated per-capability skills

This umbrella skill covers the whole surface. For focused workflows:

- **`basemind-code-search`**: outlines, symbol search, usages, grep, search by meaning.
- **`basemind-git-history`**: log, blame, diffs.
- **`basemind-documents`**: document search and memory.
- **`basemind-comms`**: coordinating with other agents in the same repo over the broker.
- **`basemind-cli`**: the same surface driven headlessly from the CLI.

## When to reach for it (instead of `grep` / `read_file`)

- **Locating a symbol**: "where is `Foo` defined?", "find the constructor for `Bar`".
- **Following callers**: "what calls `process_file`?", "what imports this module?".
- **Mapping a file's shape** before reading it: which symbols, in what order, with what signatures.
- **Walking recent history**: "what changed in this file in the last 20 commits?", "when did this
  symbol last change?".
- **Blame and ownership**: "who last touched this function?", "what commit introduced this line?".
- **Diffing across revisions**: "what symbols did this branch add?", "show the hunks for `foo.rs`
  between HEAD~5 and HEAD".

If you are about to open more than two or three files just to learn structure, stop and use
basemind first. The tools return paths and line numbers; read source only once you know the span.

## Context economy

basemind tools return **paths, 1-based line numbers, and signatures, not file bodies**, so a
structural answer costs a fraction of the tokens of reading source.

- **`code:outline` before you open a file.** Then `code:expand` the one symbol or line span you need
  instead of the whole file.
- **`code:symbols` instead of `grep`/`rg` for a definition.** It matches indexed symbol names and
  skips the comment, string and test-name noise.
- **`code:references` instead of grepping call sites.** Indexed call edges, not text matches.
- **`code:grep` instead of shelling out to ripgrep.** The pattern is literal text unless you pass
  `"regex":true`; every hit carries its line and the enclosing symbol.
- **`admin:rescan` after you edit code**, not a server reconnect. Pass `paths` to limit it to the
  files you touched.
- **Do not re-read a file basemind already mapped.** If the outline answered the question, stop.

Drop to raw shell, grep, or git only when no basemind tool covers the question.

## Tool routing

| Question | Call |
|---|---|
| "What's the shape of file F?" | `code {"mode":"outline","path":"src/store.rs"}` |
| "Where is X defined?" | `code {"mode":"symbols","name":"parse_config","kind":"function"}` |
| "I only half remember the name" | `code {"mode":"symbols","name":"prsconf","fuzzy":true}` |
| "Show me this one symbol's body" | `code {"mode":"expand","path":"src/store.rs","name":"open"}` |
| "Where does this string appear?" | `code {"mode":"grep","pattern":"cache_root(","path_contains":"src/"}` |
| "Regex over code?" | `code {"mode":"grep","pattern":"fn \\w+_call","regex":true}` |
| "Find code by meaning, not spelling" | `code {"mode":"semantic","query":"retry a failed upload with backoff"}` |
| "What calls X?" (any definition of the name) | `code {"mode":"references","name":"open_store"}` |
| "What calls anything named like X?" | `code {"mode":"references","name":"open_"}` |
| "What calls this specific definition?" | `code {"mode":"callers","name":"open_store","path":"src/store.rs"}` |
| "What implements / extends X?" | `code {"mode":"implementations","trait_name":"Drawable"}` |
| "What imports module M?" | `code {"mode":"dependents","module":"tokio::sync"}` |
| "Which definition does this reference bind to?" | `code {"mode":"definition","path":"src/main.rs","line":42,"column":0}` |
| "Which file is named like X?" | `code {"mode":"find","query":"readme"}` |
| "What files are indexed under a directory?" | `code {"mode":"files","path_contains":"src/mcp/"}` |
| "What changed recently?" | `git {"mode":"recent"}` |
| "Which commits touched file F?" | `git {"mode":"touching","path":"src/store.rs","limit":5}` |
| "Which commit mentions X?" | `git {"mode":"search","pattern":"fix race"}` |
| "When did symbol X change?" | `git {"mode":"symbol_history","path":"src/store.rs","name":"open"}` |
| "Show one commit" | `git {"mode":"show","sha":"HEAD~1"}` |
| "Who wrote this symbol?" | `git {"mode":"blame_symbol","path":"src/store.rs","name":"open"}` |
| "What's dirty in the working tree?" | `git {"mode":"diff"}` |
| "What did I change in file F?" | `git {"mode":"diff","path":"src/store.rs"}` |
| "Diff file F between revisions" | `git {"mode":"diff","path":"src/store.rs","rev_old":"HEAD~1","rev_new":"HEAD"}` |
| "Search PDFs / markdown / config / data files" | `memory {"mode":"documents","query":"how releases are versioned"}` |
| "Remember this for future sessions" | `memory {"mode":"put","key":"decision/auth-tokens","value":"Tokens rotate every 24h.","tags":["auth"]}` |
| "Recall something stored earlier" | `memory {"mode":"search","query":"token rotation"}` |
| "What's indexed? What's HEAD / branch?" | `admin {"mode":"status"}` |
| "Refresh the index after editing code" | `admin {"mode":"rescan","paths":["src/store.rs"]}` |
| "Fetch the next page" | pass the response's `next_cursor` back as `cursor` |

Churn ranking, regex path filters over history, deleting a note, cache administration and the usage
summary are CLI only: `basemind git churn`, `basemind git by-path <regex>`,
`basemind memory delete <key>`, `basemind cache stats|gc|clear`, `basemind admin telemetry`.

## Setup (one-time per repo)

basemind needs an index before it can answer queries. The index lives in a machine-global cache
(Linux `~/.local/share/basemind/`, macOS `~/Library/Application Support/basemind/`; override
`BASEMIND_DATA_HOME`), keyed by workspace, never inside your repo. From the repo root:

```sh
basemind scan
```

This walks the tree, parses with tree-sitter, and writes a content-addressed blob store + Fjall
inverted index into the machine-global cache. A few seconds for small repos, ~22 s for an ~80k-file
TypeScript monorepo.

The MCP server is launched by the host (`basemind serve`, wired up in `.claude-plugin/plugin.json`
for you). You do not start it manually.

Re-run `basemind scan` after large changes, or run `basemind watch` to keep the index fresh on file
save. A tool that reports an empty index says so in its result: run `admin {"mode":"rescan"}` or
`basemind scan`.

## Examples

### Locating a symbol

```text
code {"mode":"symbols","name":"MapCache"}
→ src/mcp/mod.rs:79 MapCache (struct)
  src/mcp/mod.rs:88 MapCache (impl)
```

### Following call sites

```text
code {"mode":"references","name":"process_file"}
→ src/scanner.rs:142 process_file
  src/scanner.rs:201 process_file
```

### Outline a file, then read one body

```text
code {"mode":"outline","path":"src/mcp/tools.rs"}
→ 31 code:outline (function)
  52 code:symbols (function)
  ...

code {"mode":"expand","path":"src/mcp/tools.rs","name":"code:outline"}
```

A 1000-line file becomes a 30-line table of contents.

## Notes

- All paths are repository-relative with forward-slash separators. `line`, `end_line` and `column`
  are 1-based; `end_line` is inclusive.
- An argument a tool does not take is rejected with a did-you-mean and the accepted list, never
  silently ignored. A failure the caller can fix is a tool result with `isError` that names the fix.
- Every list takes `limit` and `cursor` and returns `next_cursor`. A list is trimmed to a default
  budget of 6000 tokens and then sets `budgeted`: raise `max_tokens` or follow `next_cursor`.
  Defaults: `code:symbols` / `code:grep` / `code:references` 100, `code:find` 200, `code:outline` 500
  symbols, `code:semantic` / `memory:documents` 10, `git:<mode>` 20.
- `code:symbols` ranks the exact name first, then prefix, then substring; `"fuzzy":true` adds fuzzy
  subsequence matches last. Each row says which with `match`, and `total` counts the whole corpus.
- `code {"mode":"references","name":"bar"}` matches the identifier exactly, with no scope resolution: `Foo::bar()`
  and `bar()` are calls to `bar`, `bar_baz()` is not. `"match":"substring"` widens it. Add `path` to
  pin one definition: the response names that `definition`, and a hit then has `resolved: true`
  (proven to bind to it), `resolved: false` (checked, not proven) or no `resolved` (not checked);
  `resolution` says why when no hit could be checked (`unsupported for <language>`,
  `no resolution facts for this file`, `no resolution facts for this definition`). A missing file
  or symbol is an error, and so is a name that several definitions in the file share, until you
  add `line` (any line inside the one you mean). A pinned file edited since it was indexed is an
  error naming `admin:rescan`.
- `code:semantic` reports which retrieval lanes ran (`lanes_ran`) and which could not, with the
  reason (`lanes_unavailable`).
- `code:grep`'s `path` is a literal substring of the repo-relative path, never a glob.
- A cursor continues only the call that returned it, with the same arguments apart from `limit`
  and `max_tokens`. On another query, or after a rescan or a new commit, the call is an error:
  repeat it without `cursor`.
- A scalar sent as a string (`"limit":"10"`, `"regex":"true"`) is accepted; any other type error
  names the field.
- `code:outline`, `code:symbols` and `code:grep` cover code only. A markdown or config/data file is
  a document: `code:find` lists it, `memory:documents` searches its contents, `code:expand` with a line
  span reads it.
- A `notice` field means the result is incomplete and says why (empty index, scan in progress).
- The git tools require `basemind serve` to be running inside a git repository.
- `code:semantic` needs the `code-search` Cargo feature, `memory:documents` needs `documents`, and the
  memory tools need `memory` (all in `--features full` and in the release binary). Without the
  feature the tool answers with an error naming it.
- Memory is scoped by the normalised `origin` remote URL (`git@github.com:Foo/bar.git` and
  `https://github.com/Foo/bar/` collapse to the same scope key): clones of the same repo share
  memory; unrelated repos do not see each other's entries.
- `memory:documents` searches this repo's scope by default. Pages an older version ingested from the web
  stay under scope `web:<host>` and are no longer refreshed; pass `"scope":"web:<host>"` to search
  one host's pages.
- MCP resources are available for hosts that attach them: `basemind://status`,
  `basemind://outline/{path}` and `basemind://memory/{key}`.
