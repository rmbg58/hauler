---
name: hauler
description: Fast, resumable, verifiable file downloads. Use whenever a task needs to fetch a file, model, dataset, release asset, archive, or an entire GitHub repository, including Chinese requests such as 下载文件 / 下载模型 / 下载数据集 / 克隆仓库 — especially when curl/wget would be slow, gets interrupted, or the result must be integrity-checked.
---

# hauler

Binary: `{{HAULER_BIN}}`
Default download directory: `{{DOWNLOAD_DIR}}`

`hauler` is a multi-connection downloader built for automated agents. It returns
JSON on stdout, checks integrity, resumes from byte offsets, and routes through
mirrors for GitHub / HuggingFace / PyPI / npm.

## Use it instead of curl or wget when

- the file is larger than a few megabytes, or the link is cross-border / slow;
- the download must survive an interruption (CI timeouts, suspended laptops);
- you need to prove the bytes are correct (`--sha256`, or a GitHub repo);
- the source is a GitHub repository and you need the files, not a tarball;
- you are fetching a gated model or a private asset and need auth headers.

Plain `curl -O` is still fine for a few KB or a quick probe.

## Commands

```bash
# Single file. Returns {"task_id": ...} immediately; --start runs it to completion.
{{HAULER_BIN}} submit "<url>" --output "<path>" --sha256 <hex> --start

# Check progress / wait for a result (JSON).
{{HAULER_BIN}} status <task_id>
{{HAULER_BIN}} wait   <task_id> --timeout 3600

# Interrupt and continue later; no bytes are re-downloaded.
{{HAULER_BIN}} pause  <task_id>
{{HAULER_BIN}} start  <task_id>

# A whole GitHub repository. Just submit the URL: repository pages, tree URLs,
# codeload zip/tar links and repo archive URLs are routed to repo mode AUTOMATICALLY.
# --output is the destination DIRECTORY. Do not ask the user which mode to use.
{{HAULER_BIN}} submit "https://codeload.github.com/owner/name/zip/refs/heads/main" --output "<dir>" --start

# Only when you need an explicit token, ref or subdirectory override:
{{HAULER_BIN}} repo "https://github.com/owner/name" "<dir>" --token "$GITHUB_TOKEN"

# Private / gated assets.
{{HAULER_BIN}} submit "<url>" --output "<path>" --bearer "$TOKEN" --start

# Leave bandwidth for other work: process-wide cap, not per connection.
{{HAULER_BIN}} submit "<url>" --output "<path>" --max-speed 5M --start

# Clean up records once you have read the result. Files are kept unless
# --delete-file is passed.
{{HAULER_BIN}} remove <task_id>
{{HAULER_BIN}} remove --finished
```

## Reading the result

Every command prints one JSON object. The fields that matter:

| field | meaning |
|---|---|
| `ok` / `complete` | `complete` is true only when the engine counted every byte **and** the checksum (if one was given) matched. Trust this, not the file size. |
| `integrity` | `sha256` (verified), `git_sha1` (every file in a repo task verified against its git blob id), `size` (exact length confirmed), `unverified` (unknown-length stream — the bytes may be truncated) |
| `kind` | `http`, `repo` or `torrent`. A `repo` task's `path` is a directory. |
| `speed_bps`, `eta_secs` | live throughput and estimate; `null` when idle |
| `error` | human-readable reason when `ok` is false |

Do not treat a non-zero file size as success. If `complete` is false, the file
on disk is a partial that can be resumed — call `start` again later rather than
re-downloading from zero.

## Notes

- GitHub repository/archive URLs go through repo mode automatically; GitHub
  release assets, `raw.githubusercontent.com` files and `blob/...` links stay on
  the ordinary HTTP path. No `--repo` flag exists and none is needed.
- `magnet:` links and `.torrent` URLs work, but only in a build with the `bt`
  feature; the default binary answers with a build instruction instead. If a
  torrent task fails with "not compiled into this build", say so rather than
  retrying - rebuilding is the only fix.
- With an unknown-length stream (`integrity: "unverified"`), a truncated body is
  indistinguishable from a clean end of file. Pass `--sha256` whenever the
  publisher provides one.
- The task state lives in `<download dir>/tasks.json`; concurrent `hauler`
  commands (and the GUI) share it safely.
- Relative `--output` paths are resolved against the download directory from
  `<download dir>/settings.json` (the state dir when unset), not the process cwd.
  Prefer absolute paths anyway. The same settings file supplies default connection
  count and speed cap to all three entry points; no token is stored there.
- Remove finished records after reading them, so a long-lived workspace does not
  accumulate thousands of entries. `remove` refuses a task that is still
  running — `cancel` it first.
