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

Every download/status invocation prints a single JSON object on stdout,
including failures (`ok:false`, `error` explains why). Exit status is 0 on
success, 1 when the task or command failed, 2 on usage errors; stderr carries
logs only. `--help`, `--version`, `install`, `mcp` and `gui` are the exceptions.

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
{{HAULER_CMD}} submit "<url>" --output "<path>" --sha256 <hex> --start

# Check progress / wait for a result (JSON).
{{HAULER_CMD}} status <task_id>
{{HAULER_CMD}} wait   <task_id> --timeout 3600

# Interrupt and continue later; no bytes are re-downloaded.
{{HAULER_CMD}} pause  <task_id>
{{HAULER_CMD}} start  <task_id>

# A whole GitHub repository. Just submit the URL: repository pages, tree URLs,
# codeload zip/tar links and repo archive URLs are routed to repo mode AUTOMATICALLY.
# --output is the destination DIRECTORY. Do not ask the user which mode to use.
{{HAULER_CMD}} submit "https://codeload.github.com/owner/name/zip/refs/heads/main" --output "<dir>" --start

# Only when you need an explicit token, ref or subdirectory override:
{{HAULER_CMD}} repo "https://github.com/owner/name" "<dir>" --token "$GITHUB_TOKEN"

# Private / gated assets.
{{HAULER_CMD}} submit "<url>" --output "<path>" --bearer "$TOKEN" --start

# Leave bandwidth for other work: process-wide cap, not per connection.
{{HAULER_CMD}} submit "<url>" --output "<path>" --max-speed 5M --start

# Clean up records once you have read the result. Files are kept unless
# --delete-file is passed.
{{HAULER_CMD}} remove <task_id>
{{HAULER_CMD}} remove --finished
```

## Reading the result

Every command prints exactly one JSON object. The fields that matter:

| field | meaning |
|---|---|
| `ok` / `complete` | `complete` is true only when the engine counted every byte **and** the checksum (if one was given) matched. Trust this, not the file size. |
| `integrity` | `sha256` (verified), `git_sha1` (every file in a repo task verified against its git blob id), `size` (exact length confirmed), `unverified` (unknown-length stream — the bytes may be truncated) |
| `kind` | `http`, `repo` or `torrent`. A `repo` task's `path` is a directory. |
| `speed_bps`, `eta_secs` | live throughput and estimate; `null` when idle |
| `error` | human-readable reason when `ok` is false |
| `timed_out` | true when `wait` hit its timeout; this is NOT a failure (`ok` stays true, `status` is `active`/`pending`, the download keeps running — call `wait` again or `status`) |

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
  A leading `~` is expanded. If `--output` is an existing directory or ends in
  `/`, the file name is derived from the URL and placed inside it. Prefer full
  absolute paths anyway. The same settings file supplies default connection
  count (16) and speed cap to all three entry points; no token is stored there.
- Submitting the same URL + output again returns the existing task instead of
  duplicating it. Pass `--refresh` to force a re-probe and restart when a fixed
  URL now serves different content; a failed task is re-probed automatically.
- URLs missing a scheme (`example.com/file.zip`) are accepted and treated as
  `https://`. Mirrors cover GitHub / codeload / raw.githubusercontent.com,
  HuggingFace, files.pythonhosted.org (aliyun + TUNA), pypi.org and npm.
- A page URL is refused, not saved: `submit` fails with "returns an HTML page"
  when the response is `text/html` and is not an attachment. Do not retry it and
  do not lower the guard unless the user explicitly wants the page itself
  (`--allow-html`). Resolve the direct file URL first.
- A proxy can be supplied with `--proxy http://127.0.0.1:7890` (http/https/socks5)
  or `HAULER_PROXY`; it applies to HTTP tasks and to `repo` tasks alike. `NO_PROXY`
  is still honoured for hosts that should go direct.
- Prefer `--cacert /path/ca.pem` (or `HAULER_CA_BUNDLE`) when a MITM proxy's CA
  is not in the system store. `--insecure` is the last resort and warns on start.
- A response with `Content-Encoding` other than `identity` is refused: range
  offsets would describe compressed bytes, so no file could be assembled. Do not
  work around it; fix the proxy/origin that re-encodes the body.
- `wait` timing out is normal for long files: it returns `timed_out:true` with
  exit code 0 and the transfer continues in the background. Do not treat it as
  an error or re-submit; wait again or poll `status`.
- Remove finished records after reading them, so a long-lived workspace does not
  accumulate thousands of entries. `remove` refuses a task that is still
  running — `cancel` it first.
- Repository downloads try a codeload `tar.gz` first when the tree has 32+ files
  and fits 512 MiB, verifying every extracted file against its git blob id. The
  stream is abandoned if it cannot pull 128 KiB in 2 s, and any file that fails
  its hash is fetched the normal per-file way. Pass `--no-archive` (or set
  `repo_archive: false` / `HAULER_NO_ARCHIVE=1`) only when a proxy corrupts
  long-lived streams - the archive can save requests, never skip a check.
