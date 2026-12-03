# 变更记录

遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## 0.2.7 — 2026-12-04

**界面**

- 中英文 / 数字不再错位：检测到 CJK 字体时，把它放到 Proportional 与 Monospace 字体族的首位，
  让同一行里的中文、字母和数字共用同一字面与基线。
- 所有按钮统一为固定高度、文字垂直居中，标题栏、弹窗与任务卡片里的按钮不再出现文字溢出或裁切。
- 设置图标换成手绘的实心齿轮（不依赖字体 glyph）；任务卡片悬停时右侧出现较大的半透明圆形 X，
  不可见时也保留位置，因此「打开」按钮和状态文字不会随悬停左右移动。
- 顶部只保留紧凑的一行：设置图标 + 下载输入框 + 添加按钮，不再为了一个图标空出一整行。
- 下载输入框支持**批量链接**：每行一个 URL，`Cmd/Ctrl + Enter` 一次添加全部；
  多链接时忽略手动输出路径，各任务独立下载到配置的默认目录。

**批量操作**

- 移除旧的「批量」模式与逐行复选框，改为顶部的「清除记录」按钮：
  弹窗默认全选所有已结束任务，可全选 / 全不选 / 逐项取消。
- 两个动作表述明确：「删除所选记录 (N)」只删记录；「同时删除文件…」才进入文件删除二次确认，
  并列出具体路径。两步之内完成，不会把「删记录」和「删文件」混为一谈。

**构建**

- Release 工作流重做：个人账号只有 1 个 macOS runner，原先 4 个 macOS job 里总有几个
  排队 15 分钟后被取消，导致 `Publish GitHub Release` 跳过（v0.2.2 ~ v0.2.6）。
  现在四个 macOS 产物（arm64/x86_64 × 默认/full）在**同一个 job 内顺序构建**，
  并给整个工作流加串行锁，避免多个 tag 再次互相挤占。

## 0.2.5 — 2026-12-03

**界面**

- 去掉应用内重复的 `hauler` 大字：macOS 标题栏已经有，省出的高度还给内容。
- 「设置」改为手绘齿轮图标（不依赖字体），悬停显示文字提示。
- 任务卡片右侧悬停即出现垃圾桶图标，点击走同一套删除确认；底部工具栏的「删除记录」已移除。
- 新增任务列表「批量」模式：每行出现复选框（运行中的任务不可选），顶部出现「删除所选 (N)」，
  走同一套默认只删记录的确认弹窗。「清除已完成」保留为小按钮，不再像灰色文字。
- 没有选中任务且没有状态消息时，底部工具栏不再显示空白的「选择一个任务后可操作」。
- 统一统计、按钮与指标文字的字号（11.5 / 12），避免行内文字忽大忽小。

## 0.2.4 — 2026-12-03

**新增**

- GUI 顶栏新增「设置」，可配置**默认下载目录**、默认并发连接数、默认限速与外观
  （跟随系统 / 浅色 / 深色），设置保存在状态目录的 `settings.json`（权限 0600）。
  相对 `--output` 会基于这里配置的目录解析，CLI / MCP / GUI 共用同一份配置；
  绝对路径始终优先。不保存 GitHub token，凭据仍只在单次提交时使用。
- 已完成记录右侧直接有「打开」按钮，不需要先选中再去底部工具栏点击。

## 0.2.3 — 2026-12-03

**变更**

- **GitHub 仓库链接现在自动走 repo 模式**，`submit` / GUI / MCP `download_submit` 都一样，
  不需要用户知道或选择 `repo` 命令。识别仓库页、`tree/<ref>/<subdir>`、`archive/...`、
  codeload zip/tar.gz 与 `git@github.com:` 形式；Release 附件、raw 文件和 `blob/...`
  单文件仍走普通 HTTP。`--output` 对 repo 任务是**目录**。
  codeload 的 zip 既没有 `Content-Length` 也不接受 `Range`，16 KB/s 的单流无法靠加连接解决，
  所以自动路由是唯一有效的加速路径（同一链路 repo 模式实测约 300 KB/s）。
- repo 任务进入普通 `submit/start/status/wait` 生命周期：状态为 `kind: "repo"`，
  每秒上报进度与速度，完成后 `integrity` 标为 `git_sha1`（每个文件都按 GitHub tree API
  给出的 blob id 校验过）。暂停/取消会停止后续文件，且不会被随后返回的后台结果改回 `complete`。
- GUI 的「删除记录」与「清除已完成」不再直接落盘：先弹窗，默认只删记录；
  只有当选择「同时删除文件」并二次确认、且列出具体路径后才会删除文件，按 Esc 或取消均不改动。
  仓库 / 种子这类目录型输出不会被递归删除（目录里可能有用户自己的文件），
  `remove --delete-file` 现在如实返回实际删除的文件数。
- GitHub 主机名改为精确匹配，避免 `evilgithub.com` 这类后缀伪装域名被当成 GitHub 源。

**修复**

- GUI 下载速度每秒闪烁：引擎按秒采样，某些窗口内字节增量为 0，界面此前直接删掉整行，
  导致指标行反复消失、卡片跳动。现在保留最近一次采样最多 3 秒，从未采样时显示 `—`。

## 0.2.2 — 2026-12-03

**修复**

- **GUI 从 Finder 启动后所有下载都失败**（`cannot open …: Read-only file system`）：
  相对输出路径此前按进程 cwd 解析，而 .app 的 cwd 是 `/`。现在相对路径一律落在
  状态目录（`--dir`）下，绝对路径原样保留。
- GUI 粘贴 GitHub 归档链接（如 `codeload.github.com/…/zip/refs/heads/main`）时，
  文件名取最后一段得到 `main`，没有扩展名、任何程序都打不开。现在推导为
  `<repo>-<branch>.zip` / `.tar.gz`。

**新增**

- `hauler remove <task_id>... [--finished] [--delete-file]`，以及 MCP 工具
  `download_remove`，GUI 中的「删除记录」与「清除已完成」。
  记录以墓碑形式保留在 `tasks.json` 中并参与多进程合并，因此长驻的 GUI 不会把
  已删除的记录写回来；**运行中的任务拒绝删除**，需先 `cancel`。
- 源站不返回 `Content-Length` 时（codeload 的 zip 就是这样），GUI 此前画一条永远
  为空的进度条，看起来像卡死。现在改为扫动的不确定进度条，并写明「大小未知」
  与「源站未提供大小，无法并发与续传」。

## 0.2.1 — 2026-12-03

预编译产物分两个版本，源码不变，只改编译时打开的 feature。

**新增**

- Release 同时提供**默认版**与 **`-full` 完整版**：完整版额外含 `hauler gui`（egui/wgpu）
  与 `magnet:` / `.torrent` 支持，共八个平台产物（Linux musl 不提供完整版）。
- 安装脚本支持 `HAULER_VARIANT=full`（Windows 为 `$env:HAULER_VARIANT='full'`）选择完整版，
  SHA-256 校验与 agent 注册流程完全一致。
- CI 为完整版增加 Linux 图形库构建依赖（xkbcommon / wayland），并给构建任务加 40 分钟超时。

**修复**

- 完整版在 Linux 上编译失败（`The platform you're compiling for is not supported by winit`）：
  关掉 eframe 默认 feature 时连带丢掉了 `x11` / `wayland` 两个窗口后端，现已显式打开。

**其它**

- 新增项目图标 `assets/logo.svg` 与全套派生位图，GUI 窗口图标与 Windows 可执行文件图标
  均从此生成（`scripts/make-icons.sh` 可重建）。

## 0.2.0 — 2026-12-03

一键接入与可靠性加固。

**新增**

- `hauler install`：自动检测本机的 MCP 客户端（Claude Desktop / Cursor / Windsurf / Cline / Codex / Claude Code）
  与 skill 目录，把 hauler 注册进去；幂等合并、写入前备份、`--dry-run` / `--print` / `--uninstall`。
- 随安装写入的 `SKILL.md`，内含"何时该用 hauler、结果里哪个字段代表成功"的判断依据。
- `scripts/install.sh` / `scripts/install.ps1`：一行命令装完，下载后按随发布的 SHA-256 校验。
- `hauler repo`：GitHub 仓库逐文件下载 —— 每文件并行、每文件 git blob SHA-1 校验、每文件续传、blob 级去重。
- `--mirror-auth`：显式允许把请求头发给镜像主机（默认禁止）。
- `diagnose` 输出 `chosen_url` / `mirrors_tried` / `authenticated` 等字段。

**修复**

- 响应体被截断时不再报告为完成：已知长度的分片必须在字节数凑齐后才置 `done`。
- 流式下载续传不再把断点之前的内容写成零；服务端不认 Range 时丢弃已有部分重下，而不是追加。
- 任务状态为 `complete` 但输出文件已被删除时，`start` 会重新下载，而不是直接返回旧的"成功"。
- 所有失败路径都会把任务置为 `error` 并记录原因，不再让任务永远停在 `active`。
- 续传前比对 `ETag` / `Last-Modified` / 长度，远端已变更时作废旧分片，避免新旧字节拼接。
- 分片级空闲超时（60 秒），对端挂住不再让任务永久占用。
- HTTP 416 给出明确原因，而不是笼统的"所有候选失败"。
- 状态文件损坏或被截断时不再被静默当成"没有任务"（那样下一次写入会清空全部任务）：
  保留副本为 `tasks.json.corrupt` 并告警。
- 每个进程使用独立的临时文件写状态，两个进程同时写入不会再产生截断的 `tasks.json`。
- 输出目录不可写、文件无法打开或读取时，任务置为 `error` 并记录原因，不再永远停在 `active`。
- 响应体比申请的字节区间更长时截断在分片边界，不会写进相邻分片造成两个写入者互相覆盖。
- 长驻进程（MCP 服务、GUI）对其它进程刚创建的任务执行 `start` / `pause` / `cancel`
  不再返回 "not found"。
- `wait` 不会对另一个进程正在下载的任务再启动一个写入者（改为观察输出文件的写入时间）。
- 限速的突发额度不再超过一秒的量：`--max-speed 1K` 之前允许 64 KiB 的突发。
- Codex 配置里手写的 `[mcp_servers.hauler]` 表会被识别，不会再追加一份导致 TOML 重复键。
- 零字节文件残留的 `.hauler-part` 会被清理，不再因为一次 416 判为失败。
- MCP 工具的错误输出改为 JSON 序列化，原因里带引号或换行时不再产生非法 JSON。
- `repo` 模式拒绝绝对路径、`..`、空名与 NUL，压缩包无法写到目标目录之外。
- `repo` 模式 Range 写入越界与短响应会失败而不是静默接受。
- 请求强制 `Accept-Encoding: identity`，Range 偏移始终对应原始字节。
- **凭据不再发给镜像主机**：名字里带 `auth` / `cookie` / `token` / `key` / `secret` / `session` /
  `signature` / `credential` / `password` 的请求头只在请求原站时发送。

**变更**

- 多个进程共用 `tasks.json` 时按单调序列号合并状态，暂停/恢复不会再互相覆盖。
- `--help` 补全所有参数说明。

## 0.1.0 — 2026-12-03

首个版本。

- 纯 Rust 下载内核：tokio + reqwest(rustls)，多连接 Range 分片，镜像探测优选，断点续传。
- MCP stdio 服务（9 个工具）与 CLI，全部输出纯 JSON。
- SHA-256 校验、实时速度与 ETA、分片级自动重试（指数退避）。
- 可选 egui 原生 GUI（`--features gui`），可选 BitTorrent / 磁力（`--features bt`）。
- 五平台 CI：macOS arm64 / macOS x86_64 / Linux gnu / Linux musl / Windows，自动发布 Release。
