---
description: Ask basemind anything about the current codebase — outlines, refs, callers, git history, blame, diffs, docs, memory.
argument-hint: <question about the codebase>
name: bm
---

<!--
AI-RULEZ :: GENERATED FILE — DO NOT EDIT
Content-Hash: blake3:a4cae40ce134176c586a8b248fb34523ddf3746a519251d8be82fde9daa14331
Source-Hash: blake3:5f65767c5d8cf7aa48fe8e5cb88d9a040cdf4896162b3386a68a37a79b2fef3e
Schema-Version: v1
-->

# bm — ask basemind anything about this codebase

Answer the user's question using the basemind MCP server instead of reading files or shelling
out to grep/git.

## When to use

Invoke with a natural-language question about this repo's code, history, or documents —
`/bm <question>`. Use it instead of manually picking a tool when you just want an answer.

## How to use

```text
/bm where is MapCache defined?
/bm what calls process_file?
/bm who last touched src/scanner.rs?
```

Route the question to the tool that answers it directly:

| Example question | Tool |
|---|---|
| "Where is X defined?" | `code {"mode":"symbols","name":"MapCache"}` |
| "What calls X?" | `code {"mode":"references","name":"process_file"}`; add `"path"` to pin one definition |
| "What's the shape of this file?" | `code {"mode":"outline","path":"src/scanner.rs"}` |
| "Show me that function" | `code {"mode":"expand","path":"src/scanner.rs","name":"process_file"}` |
| "Where does this string appear?" | `code {"mode":"grep","pattern":"cache_root("}` (add `"regex":true` for a regex) |
| "Which file is named like X?" | `code {"mode":"find","query":"readme"}` |
| "What changed recently?" | `git {"mode":"recent"}`; `git {"mode":"touching","path":"src/scanner.rs"}` for one file |
| "Who last touched this?" | `git {"mode":"blame","path":"src/scanner.rs"}`; `git {"mode":"blame_symbol","path":"src/scanner.rs","name":"process_file"}` |
| "What's dirty, or what changed between revisions?" | `git {"mode":"status"}` / `git {"mode":"diff","path":"src/scanner.rs","rev_old":"HEAD~1","rev_new":"HEAD"}` |
| "Where's the churn?" | CLI only: `basemind git churn` |
| "Search PDFs/docs in the repo by meaning?" | `memory {"mode":"documents","query":"how releases are versioned"}` |
| "Recall something remembered earlier?" | `memory {"mode":"search","query":"token rotation"}`, or `{"key":"…"}` / `{"prefix":"…"}` |
| "Remember this for later sessions?" | `memory {"mode":"put","key":"decision/x","value":"…"}` (delete: `basemind memory delete <key>`) |
| "Refresh the index after editing code?" | `admin {"mode":"rescan","paths":["src/scanner.rs"]}` |

## Notes

- The tools are always loaded: call them directly, no tool search needed. An unknown argument is
  rejected, and line numbers are 1-based.
- Answer with paths, line numbers, and signatures — read whole files only after a tool has
  located the exact span you need.

## See also

The `basemind` skill for the full tool-routing table and context-economy discipline.
