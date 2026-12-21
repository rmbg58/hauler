<p align="center">
  <img src="assets/logo-256.png" width="128" alt="hauler">
</p>

# hauler

**为机器调用而生的下载器。** 纯 Rust 单文件，MCP 与 CLI 双通道，多连接 Range 分片、断点续传、逐文件校验。

[![license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)](#安装)
[![rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](https://www.rust-lang.org)
[![binary](https://img.shields.io/badge/binary-single%20file-brightgreen.svg)](#三种构建形态)

绝大多数下载工具假设用户是坐在电脑前的人：输出给人看、路径是相对的、失败靠人重试。
hauler 反过来假设调用方是 **AI agent**：stdout 只有 JSON，路径一律绝对，成功与否由证据决定而不是由文件存在决定。

它同时也是一个好用的命令行工具。但每个设计选择，都是为了让一个 agent 能安全地、可验证地拿到它要的文件。

---

## 目录

- [它解决什么问题](#它解决什么问题)
- [安装](#安装)
- [30 秒上手](#30-秒上手)
- [接入 AI Agent：MCP 还是 Skill](#接入-ai-agentmcp-还是-skill)
- [命令参考](#命令参考)
- [场景覆盖](#场景覆盖)
- [网络配置](#网络配置)
- [可靠性模型：为什么 `complete` 可信](#可靠性模型为什么-complete-可信)
- [性能说明：什么时候会快，什么时候不会](#性能说明什么时候会快什么时候不会)
- [仓库模式 `hauler repo`](#仓库模式-hauler-repo)
- [图形界面（可选）](#图形界面可选)
- [安全说明](#安全说明)
- [已知限制](#已知限制)
- [从源码构建](#从源码构建)
- [开发](#开发)
- [许可证](#许可证)

---

## 它解决什么问题

HTTP 下载有三个结构性缺陷，被大多数工具默认接受：

| 缺陷 | 后果 | hauler 的做法 |
|---|---|---|
| **一条响应就是一条流** | 单连接只能用到链路的一小段；服务器按连接限速时完全无解 | 按字节区间切成多个分片，并行 Range 请求，多个镜像可同时供片 |
| **断了就得从头** | 跨国链路、CI 超时、合盖休眠都让几十分钟白费 | 进度每秒落盘，重跑从断点继续；已完成的分片不再请求 |
| **"下完了"没有证据** | 截断的响应、被代理改写的响应、算错的偏移，都会得到一个能打开但内容错误的文件 | 逐分片核对字节数，全片完成后再核对磁盘长度，最后校验 SHA-256 / git blob SHA-1；任一不符即为失败 |

第三点最容易被忽视，也最昂贵：一个静默损坏的模型权重、数据集或压缩包，会让下游任务报出一个与下载毫无关系的错误。

---

## 安装

### 一行命令（推荐）

macOS / Linux：

```bash
curl -fsSL https://raw.githubusercontent.com/rmbg58/hauler/main/scripts/install.sh | bash
```

Windows（PowerShell）：

```powershell
irm https://raw.githubusercontent.com/rmbg58/hauler/main/scripts/install.ps1 | iex
```

脚本做三件事：从 GitHub Release 下载对应平台的二进制，用随发布一起提供的 SHA-256 校验它，然后**询问**是否执行
`hauler install` —— 把 hauler 注册到这台机器上**已经存在**的每一个 agent。默认回车即注册，输入 `n` 跳过；
它会写 MCP 配置和 `SKILL.md`，只针对已安装的客户端，其它设置原样保留、写入前留 `.bak`。

无人值守环境（CI）没有终端时会自动注册。想显式控制，可用两个环境变量：

```bash
HAULER_NO_INSTALL=1 ...   # 只装二进制，不注册 agent（不询问）
HAULER_INSTALL=1 ...      # 直接注册，不询问（自动化用）
```

要**完整版**（额外带图形界面 `hauler gui` 与磁力/BitTorrent 支持）：

```bash
curl -fsSL https://raw.githubusercontent.com/rmbg58/hauler/main/scripts/install.sh | HAULER_VARIANT=full bash
```

```powershell
$env:HAULER_VARIANT='full'; irm https://raw.githubusercontent.com/rmbg58/hauler/main/scripts/install.ps1 | iex
```

### 安装器做了什么

`hauler install` 只写它确认存在的客户端，不会为一个没装的软件创建配置。每次写入前在同目录留一份 `.bak`，
并且只合并自己那一条配置，其它工具的设置原样保留。

| 目标 | 位置 | 写入内容 |
|---|---|---|
| Claude Desktop | `~/Library/Application Support/Claude/claude_desktop_config.json` | `mcpServers.hauler` |
| Cursor | `~/.cursor/mcp.json` | `mcpServers.hauler` |
| Windsurf | `~/.codeium/windsurf/mcp_config.json` | `mcpServers.hauler` |
| Cline (VS Code) | `…/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json` | `mcpServers.hauler` |
| Codex CLI | `~/.codex/config.toml` | `[mcp_servers.hauler]` 块 |
| WorkBuddy | `~/.workbuddy/mcp.json` | `mcpServers.hauler` |
| Gemini CLI | `~/.gemini/settings.json` | `mcpServers.hauler` |
| Claude Code | `<当前目录>/.mcp.json` | `mcpServers.hauler` |
| Skill 目录 | `~/.claude/skills/`、`~/.workbuddy/skills/`、`~/.config/agents/skills/` | `hauler/SKILL.md` |

```bash
hauler install --dry-run     # 只看会改什么，不落盘
hauler install --print       # 打印配置片段，自己粘贴
hauler install --uninstall   # 从哪里加的就从哪里删掉
```

可调参数：`--download-dir`（agent 的下载落点，默认 `~/Downloads/hauler`）、`--bin-dir`（默认 `~/.local/bin`）、
`--skill-dir`、`--no-mcp`、`--no-skill`、`--no-copy`。

### 预编译二进制

不想跑脚本，从 [Releases](https://github.com/rmbg58/hauler/releases) 直接取：

每个平台出两个版本，源码完全相同，只是编译时打开的 feature 不同；体积随平台在下列量级：

| 平台 | `-` 默认版（约 5–6 MB，给 agent 用） | `-full` 完整版（约 16–23 MB） |
|---|---|---|
| macOS Apple Silicon | `hauler-macos-arm64` | `hauler-macos-arm64-full` |
| macOS Intel | `hauler-macos-x86_64` | `hauler-macos-x86_64-full` |
| Linux x86_64 (glibc) | `hauler-linux-x86_64` | `hauler-linux-x86_64-full` |
| Linux x86_64 (静态 musl) | `hauler-linux-x86_64-musl` | —（静态 GUI 不提供） |
| Windows x86_64 | `hauler-windows-x86_64.exe` | `hauler-windows-x86_64-full.exe` |

| 版本 | 内容 | 适合谁 |
|---|---|---|
| 默认版 | MCP + CLI + `repo`，HTTP 内核 | AI agent、服务器、CI —— 不需要图形库，单文件约 5 MB |
| 完整版 | 额外含 `hauler gui`（egui/wgpu）与 `magnet:` / `.torrent` | 想自己盯着任务、或要下种子的桌面用户 |

每个产物旁边都有 `.sha256`，安装脚本会自动校验。

---

## 30 秒上手

```bash
# 下载一个文件，立刻开始，等到结束
hauler submit "https://example.com/model.gguf" --output ~/models/model.gguf --sha256 <hex> --start
```

```json
{"ok":true,"task_id":"t_9c1f4a8e2b3d","kind":"http","status":"complete","complete":true,
 "total_len":4294967296,"downloaded":4294967296,"speed_bps":null,"eta_secs":null,
 "path":"/Users/you/models/model.gguf","sha256_verified":true,"integrity":"sha256","error":null,"timed_out":false}
```

字段含义：`complete` 只有在每个分片都到齐（且校验通过）时为真；`integrity` 说明完成是怎么被证明的
（`sha256` / `size` / `git_sha1` / `unverified`）；`sha256_verified` 只在提供了 `--sha256` 时非空。
**不要把"文件非空"当成成功**，看 `complete` 与 `integrity`。`wait` 超时不是失败：返回
`ok:true, complete:false, timed_out:true`，任务仍在后台运行，再 `wait` 一次即可。

`submit` 立刻返回 `task_id`；`--start` 会让它跑完并返回最终结果。也可以分步做，这在 agent 场景里更有用 ——
提交（拿到 id）与执行（占用时间）解耦，调用方超时之后可以用 `start` 从断点继续：

```bash
hauler submit "<url>" --output <path>    # {"task_id":"t_...","status":"pending",...}
hauler start  t_9c1f4a8e2b3d              # 开始 / 续传
hauler status t_9c1f4a8e2b3d              # 进度、实时速度、ETA
hauler wait   t_9c1f4a8e2b3d --timeout 3600
hauler pause  t_9c1f4a8e2b3d              # 进度留在盘上
```

需要鉴权的资源：

```bash
hauler submit "<url>" --output <path> --bearer "$HF_TOKEN" --start
hauler submit "<url>" --output <path> -H "X-Api-Key: ..." -H "Cookie: ..." --start
```

给本机其它工作留带宽（进程级总量，不是每连接）：

```bash
hauler submit "<url>" --output <path> --max-speed 5M --start
```

拉 GitHub 仓库**不需要选择模式**：把仓库页、`tree` 子目录或 codeload zip 链接原样交给 `submit`，
它会自动走逐文件的 repo 模式，`--output` 是接收文件的目录：

```bash
hauler submit "https://codeload.github.com/owner/name/zip/refs/heads/main" --output ./name --start
```

需要私有仓库的 token、指定 ref 或只要某个子目录时，再用显式命令：

```bash
hauler repo "https://github.com/owner/name" ./name --token "$GITHUB_TOKEN" --subdir src
```

### 默认下载目录与设置

GUI 左侧栏底部的「设置」可以改默认下载目录、默认连接数、默认限速和外观，
保存在状态目录的 `settings.json`；相对 `--output` 会基于该目录解析，CLI / MCP / GUI 共用同一份配置，
绝对路径永远优先。也可以直接编辑这个文件（留空 `download_dir` 就等于状态目录）：

```json
{"download_dir":"/Users/you/Downloads","connections":16,"max_speed":"","speed_profile":"smart","theme":"system"}
```

需要访问私有仓库或受限数据集时，在「添加下载 → 高级选项」里填写 Token。它只用于这一次下载，不会写入配置文件。

GUI 里删除记录沿用了同一套确认：默认只删记录，要删文件必须二次确认。
任务按行排列，固定列显示大小 / 状态 / 速度 / 剩余时间，顶栏可按状态筛选、搜索与排序。
行内悬停出现删除图标（占位固定，不挤动「打开」）。底部链接框支持每行一个链接、批量粘贴与拖入，
`Cmd/Ctrl + Enter` 添加；设置和添加按钮分别悬浮在框内右上、右下。
「清除记录」打开选择弹窗，默认全选所有已结束任务，可逐项取消：
「删除所选记录 (N)」只删记录，「同时删除文件…」才进入文件删除确认。

---

## 接入 AI Agent：MCP 还是 Skill

这不是二选一。两者解决不同的问题，`hauler install` 会同时配好：

| | **MCP**（`hauler mcp`） | **Skill**（`SKILL.md` + CLI） |
|---|---|---|
| 形态 | stdio 服务，agent 直接调用工具 | 一份给 agent 读的说明书，agent 自己执行命令 |
| 覆盖客户端 | Claude Desktop / Cursor / Windsurf / Cline / Codex / Claude Code | 任何能执行 shell 的 agent |
| 结果 | 结构化 JSON，参数有 schema | CLI 的 JSON 输出，需要 agent 自己读 |
| 独有能力 | 参数校验、工具发现、无需 shell | 能表达"什么时候该用它"这类判断依据 |
| 客户端不支持 MCP 时 | 不可用 | 仍然可用 |

**客户端支持 MCP 就用 MCP**：它省掉 agent 拼命令行、解析输出的每一步，出错面小得多。
Skill 是兜底通道，也是给 agent 的**决策依据** —— MCP 的 tool description 只能说"我是什么"，
一份 skill 能说清"什么情况下该用我、什么情况下 `curl` 就够了、结果里哪个字段才代表成功"。

### MCP 配置

安装器写入的形状（`--print` 可以原样打印）：

```json
{
  "mcpServers": {
    "hauler": {
      "command": "/Users/you/.local/bin/hauler",
      "args": ["--dir", "/Users/you/Downloads/hauler", "mcp"]
    }
  }
}
```

> **两个绝对路径都不是多余的。** agent 启动 MCP 服务时没有登录 shell，`$PATH` 里通常找不到 `hauler`；
> 它的工作目录由客户端决定，`./downloads` 会落到谁也找不到的地方。
> 所以 `command` 和 `--dir` 都必须是绝对路径 —— 这也是推荐用安装器而不是手写配置的原因。

### MCP 工具

| 工具 | 作用 |
|---|---|
| `download_submit` | 提交下载（`url`、`output`、`connections`、`sha256`、`no_mirror`、`headers`、`bearer`、`max_speed`、`mirror_auth`、`refresh`、`start`） |
| `download_start` | 开始或恢复任务 |
| `download_status` | 查询进度与可靠完成标志 |
| `download_wait` | 阻塞等待到完成或超时：超时返回 `ok:true, timed_out:true`，任务继续在后台运行 |
| `download_list` | 列出所有任务 |
| `download_pause` | 暂停，进度保留 |
| `download_cancel` | 取消任务（已下载内容保留） |
| `download_diagnose` | 解释为什么慢、还有没有优化空间 |
| `download_remove` | 删除任务记录（`ids`、`finished`、`delete_files`） |
| `download_repo` | 下载 GitHub 仓库（归档快路径 + 逐文件回退） |

---

## 命令参考

| 命令 | 说明 | 关键参数 |
|---|---|---|
| `submit` | 提交下载任务 | `--output`（必填，`~` 会展开，指向目录时自动取名）、`-c/--connections`、`--sha256`、`--bearer`、`-H/--header`、`--max-speed`、`--no-mirror`、`--mirror-auth`、`--refresh`、`--start` |
| `repo` | 下载 GitHub 仓库（先试归档，再逐文件） | `--token`（或 `GITHUB_TOKEN`）、`-c`、`--max-speed`、`--ref`、`--subdir`、`--no-archive` |
| `start` | 开始或续传 | `<task_id>` |
| `status` | 查询进度 | `<task_id>` |
| `wait` | 等待完成 | `<task_id>`、`--timeout`（默认 3600 秒） |
| `list` | 列出任务 | — |
| `pause` | 暂停 | `<task_id>` |
| `cancel` | 取消任务（已下载内容保留，可再 `start`） | `<task_id>` |
| `diagnose` | 诊断速度瓶颈 | `<task_id>` |
| `remove` | 删除任务记录（文件默认保留，`--finished` 清空所有已结束任务，`--delete-file` 连文件一起删） | `<task_id>...` |
| `install` | 注册到本机所有 agent | `--dry-run`、`--print`、`--uninstall`、`--download-dir`、`--bin-dir` |
| `mcp` | 启动 MCP stdio 服务 | — |
| `gui` | 启动图形界面（需 `--features gui` 构建） | — |

全局参数对所有子命令生效：`--proxy <URL>`、`--insecure`、`--cacert <PEM>`、`--allow-html`；均可写成环境变量或落到 `settings.json`。

全局参数：`--dir`（状态目录，同时是默认输出位置；等价于环境变量 `HAULER_DIR`）。

所有下载与状态类子命令（`submit` / `start` / `status` / `wait` / `list` / `pause` / `cancel` / `diagnose` /
`remove` / `repo`）的 stdout 都只有一个 JSON 对象（失败也是 `{"ok":false,"error":...}`，退出码 1；
用法错误退出码 2），日志与诊断信息全部走 stderr —— agent 可以无条件 `json.loads(stdout)`。
`--help` / `--version` 与 `install` 保持人类可读文本；`mcp` 走 MCP 协议，`gui` 不向 stdout 输出。

---

## 场景覆盖

| 场景 | 行为 |
|---|---|
| 服务器不支持 Range | 退化为单流顺序下载，仍然写 checkpoint，仍然校验完成 |
| 服务器不给 `Content-Length`（动态生成、chunked） | 进入流式模式，`integrity` 标为 `unverified`，见[下一节](#可靠性模型为什么-complete-可信) |
| 断线 / 进程被杀 / 合盖休眠 | 每秒 checkpoint，重跑从断点继续，已完成分片不再请求 |
| 输出文件被外部删除 | 任务仍是 `complete`，但 `start` 会发现文件不在了并重新下载，而不是返回旧的"成功" |
| 输出目录不可写 / 已被删除 | 任务直接置为 `error` 并给出失败的路径，不会永远停在 `active` |
| 状态文件损坏或被截断 | 备份为 `tasks.json.corrupt` 并告警，不会把空列表回写覆盖原有任务 |
| 多个 agent 同时操作同一任务 | 每个任务持有 `<dir>/.task-locks/<id>.lock`，第二个写入者只观察不并发写；`wait` 发现持有者进程已死（`kill -9`）立即接管，心跳超过 15 秒判定挂起后接管，接管以 detached 子进程继续，调用方超时不会打断下载 |
| 远端文件在两次运行之间被替换 | 续传前用一次带 10 秒超时的 `Range: bytes=0-` GET 取回 `ETag` / `Last-Modified` / 长度（以及是否仍支持 Range），与任务记录比对，变了就重新探测元数据并从字节 0 重下，绝不把旧字节拼进新文件。续传请求只对已有字节的分片带 `If-Range`，弱 ETag 自动跳过 |
| 服务器传输中途挂住（不回 FIN，也不发数据） | 分片级空闲超时判失败并重试，任务不会永远停在 `active`。阈值随往返延迟和重试次数自适应（3–60 秒，每次失败翻倍），重试优先换到下一个镜像。本机回环基准中，挂住一条连接的恢复时间从约 61 s 降到约 3.5 s |
| 服务器返回 416 | 明确报"远端文件比分片短，已在上游变更"，而不是把所有候选试一遍再报一句"全部失败" |
| 源站按连接限速 | 多连接分片，收益接近线性（实测 2.1x） |
| 个别连接明显偏慢 | 空闲的工作连接从最慢的分片里接管后半段，不再等它独自拖尾。本机回环基准中，8 连接里 1 条只有 1/7 速度时，完成时间从约 3.0 s 降到 0.6–0.9 s（全部正常时 0.3–0.4 s）；实际收益取决于链路 |
| 有多个镜像 | 不再先做一轮 HEAD 探测：直接对各候选发 `Range: bytes=0-` GET（总截止 15 秒），优先选支持 Range 的 206 源；非 Range 的 200 源只保留约 0.9 秒等待更好的源，HTML 页面只在无其它候选时回退报错；其余候选按延迟作为回退，不同分片可同时来自不同镜像，原站永远是最后回退 |
| 私有资源 / 受限模型 | `--bearer` 或 `-H` 注入请求头；凭据随任务持久化，续传时无需重传 |
| 需要限制带宽 | `--max-speed` 是进程级总量上限（令牌桶），不是每连接限速 |
| GitHub 仓库 | `submit` 自动识别仓库页 / `tree` / codeload 归档并路由到 repo 模式（GUI 同理），每文件独立校验、独立续传、blob 级去重 |
| 磁力 / `.torrent` | 需 `--features bt` 构建；未编译时给出明确的构建指令而不是静默失败 |
| 多个进程同时写状态 | 状态文件按序列号合并而不是整体覆盖，见下文 |
| 恶意路径（`repo` 模式） | 拒绝绝对路径、`..`、空名与 NUL，压缩包无法写到目标目录之外 |
| 链接是页面而不是文件（`text/html`） | `submit` 直接拒绝并说明原因，不建任务、不写文件。`--allow-html` 才保存页面本身；`Content-Disposition: attachment` 的 HTML 视为文件照常下载 |
| 206 的 `Content-Range` 与请求偏移不符 / 总长与任务不符 | 拒绝该响应并换源，绝不把错位的字节写进文件。206 缺 `Content-Range` 时只接受偏移 0 |
| 续传时源返回 200（文件已变或不再支持 Range） | 支持 Range 的源上拒绝拼接并换源；完全不支持 Range 的源则按整文件从 0 重写 |
| 单次 502/504/500/408 | 视为边缘节点的瞬时故障，退避重试，不再让整个任务失败；`submit` 的首次探测同样重试（3 次），不会在任务创建前被一个 502 直接终止。429/503 会遵守 `Retry-After`（探测封顶 10 s，分片封顶 30 s） |
| 磁盘写满 / 只读卷 / 无写权限 | 立即报 `error`，不走 5 次重试，错误里带路径 |
| 需要代理 / 自签证书 | `--proxy http://127.0.0.1:7890`（支持 socks5）、`HAULER_PROXY` 环境变量或 `settings.json` 的 `proxy`；TLS 默认同时信任内置根与系统证书库，`--cacert` 可追加私有 CA，`--insecure` 可跳过校验。`repo` 模式的 GitHub API 与 raw 文件走同一套配置 |
| 响应被代理重新压缩（`Content-Encoding: gzip` 而请求的是 `identity`） | 直接报错并说明原因：Range 偏移指向的是压缩流，拼出来的文件不是用户要的文件。宁可失败，不写一个坏文件 |
| `Retry-After` 是 HTTP 日期而不是秒数 | 两种形式都解析；日期已过期按"立即重试"，仍封顶 30 s |
| 0 字节文件（`Content-Length: 0`） | 按已声明长度处理，`integrity` 为 `size`，不再误报 `unverified`；204/205 明确报"没有正文" |

---

## 网络配置

代理和证书是传输层问题，三个入口共用同一份配置：

```bash
# 一次性：命令行最高优先
hauler --proxy http://127.0.0.1:7890 submit "<url>" --output "<path>" --start
hauler --proxy socks5://127.0.0.1:7891 submit "<url>" --output "<path>" --start
hauler --cacert /path/to/corp-ca.pem submit "<url>" --output "<path>" --start

# 环境变量（agent / CI 常用）
export HAULER_PROXY=http://127.0.0.1:7890
export HAULER_INSECURE=1            # 仅当代理 CA 不在系统钥匙串时
export HAULER_CA_BUNDLE=/path/ca.pem

# 持久化：$HAULER_DIR/settings.json（GUI 与 MCP 也读这里）
{"proxy":"http://127.0.0.1:7890","insecure_tls":false,"ca_bundle":"","allow_html":false}
```

TLS 同时加载内置根证书与系统证书库（macOS 钥匙串 / Linux ca-certificates / Windows 证书存储）：公司代理或 Clash 类 MITM 的私有 CA 只要装进系统就生效，不必再关校验。需要额外私有 CA 又不想改系统信任时，用 `--cacert` 指向 PEM 文件；`--insecure` 是最后手段，启动时会打印警告。

`NO_PROXY` 仍然生效：显式配置代理后，命中 `NO_PROXY` 的主机依旧直连（与 curl 的行为一致）。GUI 的「设置 → 通用」里可以直接填代理、切换证书校验、选择是否保存网页；保存后立刻重建 HTTP 客户端，不需要重启。

---

## 可靠性模型：为什么 `complete` 可信

这是 hauler 最不该出错的地方，所以它不依赖任何单一信号。

**完成判定不看文件大小。** 稀疏预分配会立刻造出一个"满大小"的空文件，`stat` 看着像下完了。
真正的完成条件是：每个分片都收到了它申请的字节区间，且全部分片完成后磁盘字节数与计数器一致。
任何一处不符，任务就是 `error`，不是 `complete`。

**EOF 不等于结束。** 对一个声明了长度的分片，提前关闭的连接意味着**传输被截断**，不是"刚好下完"。
已知长度的分片只在字节数凑齐时才置 `done`；否则按失败重试，重试耗尽后任务失败。

**远端变了就重来。** 续传前先用一次 `Range: bytes=0-` GET 取 `ETag` / `Last-Modified` / 长度，与创建任务时记录的值比对。
不一致说明上游换了文件，旧分片全部作废 —— 否则新旧字节会被拼成一个长度正确、内容错误的文件。

**`complete` 与 `integrity` 是两件事：**

| `integrity` | 含义 | 可信度 |
|---|---|---|
| `sha256` | 提供了 `--sha256`，且校验通过 | 最强：字节内容被证明 |
| `git_sha1` | 仓库模式：每个文件都对照 GitHub tree API 给出的 blob id 校验过 | 强：逐文件字节内容被证明 |
| `size` | 服务器声明了长度，全部字节到齐 | 强：长度精确，内容未证明 |
| `unverified` | 未知长度的流式下载 | **弱**：截断与正常结束无法区分 |

`integrity: "unverified"` 时，一个被截断的响应在协议层面与正常结束完全一样 —— 这不是实现缺陷，
是 HTTP 本身的信息量不足。发布方给了 SHA-256，就一定用 `--sha256` 传进来。

**状态文件是共享的。** 多个进程（两个 CLI、一个 GUI、一个 MCP 服务）可能同时操作同一份 `tasks.json`，
而"哪个状态更新"无法由状态本身推断：`paused` 该压过 `active`，但恢复之后新的 `active` 又必须压过 `paused`；
进度 checkpoint 每秒都在刷新时间戳，时间戳也分不出"重新开始"和"写了一个字节"。
所以每次真实的状态跃迁都递增一个单调序列号，合并时序列号大的赢；只增不减的字段（新任务、分片进度）按并集处理。

---

## 性能说明：什么时候会快，什么时候不会

多连接不是万能加速。实测（2026-12-03，本机 macOS / arm64，同一条出口）：

| 场景 | 单连接 | 16 连接 | 结论 |
|---|---|---|---|
| 国内 CDN（npmmirror，91 MiB） | 4.93 MiB/s | 4.39 MiB/s | **0.9x** —— 链路已饱和，多连接无用甚至略差 |
| 源站按连接限速（40 MiB，8 连接） | 80 s | 38 s | **2.1x** —— 多连接的真正收益场景 |
| GitHub Release（经代理） | 36.4 KiB/s | 50.7 KiB/s | **1.4x** —— 瓶颈在出口，不在连接数 |
| GitHub Release + 镜像路由 | — | 46.0 KiB/s | **1.4x** —— 整条国际路径被限死，镜像也救不了 |

**单条命令的固定开销也要算。** 在 macOS 上构建 HTTP 客户端需要加载系统根证书库，约 190 ms。hauler 把
`list` / `status` / `pause` / `cancel` / `wait` / `remove` 与网络解耦（只读状态文件），这些命令回到 20 ms 量级；
`submit` / `start` / `repo` 仍要建客户端，仍付这 190 ms —— 一次下载动辄数秒，这笔开销只影响「连续发很多条小命令」的场景。

**结论：多连接只在"服务端按连接限速"时有收益。** 如果瓶颈是本机出口带宽或国际链路，
加连接数、换镜像都没用 —— 这不是工具能解决的问题，任何下载器都一样。
反过来，链路本身很快时单连接就能跑满，也就不需要加速。

本机回环（256 MiB、APFS、三次取中位，2026-12-14）：分片改为独立文件句柄后，8 连接
0.72 → 0.80 GB/s，16 连接 0.70 → 0.79 GB/s，32 连接 0.68 → 0.77 GB/s。这里已经是
磁盘与协议栈的上限：再快 100 倍等于 80 GB/s，仍超过 SSD 与内存带宽；在链路上更不可能
超过运营商给的速度。所以 hauler 的目标是逼近 `min(链路, 磁盘, CPU)`，不承诺脱离物理
上限的倍数。单连接被站点限速时，能拿到的倍数上限约等于并发连接数（当前 64）；要 100×
就得开 100 条以上连接，那是增加资源，也通常违反站点策略。

`hauler diagnose <task_id>` 会直接告诉你任务卡在哪一侧，而不是让你猜：

```json
{"ok":true,"task_id":"t_9c1f4a8e2b3d","kind":"http","chosen_url":"https://…",
 "supports_range":true,"connections":16,"mirrors_tried":4,"authenticated":false,
 "downloaded":1073741824,"total":4294967296,"status":"active",
 "suggestion":"Configuration looks healthy"}
```

---

## 仓库模式 `hauler repo`

zip 包是**一条** close-delimited 流，在国际链路被压扁时有三个死穴：并发无效、断了不能续、截断了还看不出来。
`repo` 换掉整条数据通路。提交 GitHub 仓库链接时这是**默认路径**，不需要用户知道这个命令的存在：

```
GitHub API /git/trees?recursive=1   →  1665 个 blob 的 path + sha + size
        ↓
raw.githubusercontent.com/{o}/{r}/{commit}/{path}  ×  24 并发
        ↓
每个文件独立：Range 续传 → git blob SHA-1 校验 → 原子 rename
```

zip 在结构上给不了的三个能力：

1. **每文件免费校验。** Git 的 blob id 就是 `sha1("blob <len>\0" + 内容)`，tree API 直接把它给你。
   不需要额外提供任何 hash，每个文件都能证明自己没坏。
2. **每文件续传。** 中断后已完成的文件留在盘上，其余留 `.hauler-part`；下次重跑先重新哈希
   （匹配的直接算跳过），再从未完成的字节位置接着拉。树清单按 commit 缓存在状态目录的 `trees/` 下
   （最多保留 64 份），同一个 commit 第二次起不再下载 1.2 MB 的清单；哈希在阻塞线程池里做，不占异步执行器。
3. **blob 级去重。** 相同内容共享同一个 blob id。仓库里 vendored 字体、预编译 `.a`
   常常在多个目录各存一份，每个唯一 blob 只下一次，其余用硬链接。

实测（`1665` 文件 / `190.57 MiB`）：

| 场景 | 结果 |
|---|---|
| 冷启动全量（`-c 24`） | 端到端完成，重复字体只下载一次，第三份硬链接，省 **32.87 MB** |
| 纯复跑（全部命中） | 本地重新哈希 1665 个文件约 **0.2 s**；同一个 commit 的树清单已缓存，复跑不需要再下载清单 |
| 单文件单流（16 MiB 字体） | ~17 KB/s，需 ~16 分钟 |
| 单文件 4 分片（16 MiB 字体） | **233 s = 70 KB/s**，字节数精确，git blob SHA-1 通过 |

那个 **~17 KB/s 的单连接上限**解释了本机所有 GitHub 现象：`总吞吐 ≈ 连接数 × 17 KB/s`。
所以在这类链路上 `-c` 应该往大了给（`-c 48` ~ `-c 64`），不要用 16。

**多小文件时先试归档。** 逐文件路径的成本是「每文件一次往返」，文件越多越吃亏。文件数 ≥ 32 且总量
≤ 512 MiB 时，`repo` 先拉一条 codeload `tar.gz`，边解压边对每个文件重算 git blob SHA-1（`sha1("blob <len>\0" + 内容)`），
对得上才 `rename` 成真名，对不上或解压中断的文件留给逐文件路径补下；符号链接按 git 的存法还原（内容就是链接目标）。
归档只省请求，校验一条都没少。

单流并不总是更快：同一个 640 KiB 的 tarball 在同一会话里连续三次是 1.8 / 2.8 / 13.9 s，而 24 路逐文件稳定在 7 s 上下。
所以归档带观察窗——2 s 内没拉到 128 KiB 就立刻放弃、且不重试，最多浪费 2 s。实测 231 文件 / 3.2 MiB
（`BurntSushi/ripgrep`）：归档 4.23～9.87 s、网络 655 KB；逐文件 7.07～16.92 s、网络 3.34 MB，两路产物 `diff -rq` 完全一致。
不需要它时用 `--no-archive`，或在 `settings.json` 写 `"repo_archive": false`（也可设 `HAULER_NO_ARCHIVE=1`）。

`repo` 模式下 token 只发往 `api.github.com`、`raw.githubusercontent.com` 与 `codeload.github.com`（归档通道，同一信任域），不经过任何第三方镜像。

---

## 图形界面（可选）

图形界面只随 `-full` 版本提供（上面表格里的 `hauler-*-full`），也可以用
`cargo build --release --features gui` 自行构建。启动：

```bash
hauler gui                    # 跟随系统明暗外观
HAULER_THEME=dark hauler gui
```

默认版里没有 `gui` 子命令，跑会提示未知命令 —— 这是有意的：agent 场景不该为 eframe/wgpu 付出体积与编译时间。

![hauler GUI](docs-gui.png)

<details>
<summary>暗色外观</summary>

![hauler GUI dark](docs-gui-dark.png)

</details>

单文件、无 WebView、纯 Rust 绘制（egui + wgpu）。左侧栏是品牌、实时总速度、
全部 / 进行中 / 已完成 / 失败四组筛选（带计数），底部是省流 / 智能 / 极速三档限速开关和设置入口。
主区顶部是链接框（粘贴链接或拖入文件，回车开始）与唯一的实心「下载」按钮；下方一张任务卡片，
每行依次是文件类型色块、文件名（下方是来源主机与大小）、细进度条、状态标签、速度、剩余时间，
悬停时在该行右侧露出暂停 / 继续、复制链接、在文件夹中显示、删除记录。
完成的任务不画满格进度条，只在类型块角上打一个绿色对勾，让已结束的区块看起来是"已归档"的。
默认下载目录、连接数、限速与外观在设置里改；`task_id` 与完整路径退到悬停提示。
所有网络调用都在 tokio runtime 上执行 —— 输入框和窗口不会因为一次探测而冻住。

---

## 安全说明

- **无遥测、无后台外联。** 除了你提交的 URL 与下文的镜像候选，hauler 不连接任何主机。
- **镜像即第三方。** `gh-proxy.com`、`ghfast.top`、`hf-mirror.com`、阿里云 PyPI、清华 TUNA、npmmirror 等镜像替你取文件，
  它们不应该看到你的凭据。因此凡是名字里带 `auth` / `cookie` / `token` / `key` / `secret` /
  `session` / `signature` / `credential` / `password` 的请求头，**只在请求原站时发送**，
  任何镜像候选都收不到。少数只在其镜像上才可解析的受限源可以用 `--mirror-auth` 放开这一限制 ——
  那是明确地把 token 交给第三方，请自行判断。
- **凭据会落盘。** `--bearer` / `-H` 传入的请求头随任务写进 `<dir>/tasks.json`，因为续传需要它们。
  状态文件在 unix 上以 `0600` 写入（仅属主可读）。建议使用短时效、最小作用域的 token，
  并避免在多用户机器的共享目录里使用长期凭据。
- **同一目录可多进程共用。** 状态文件的读-改-写用 `tasks.json.lock` 串行化（advisory 锁，进程退出即释放），
  CLI、MCP 服务与 GUI 指向同一个 `--dir` 时不会互相覆盖任务列表。
- **跨域重定向不带凭据。** 跟随跳转到不同主机时，`Authorization` 不会一起跟过去。
- **`repo` 模式防目录穿越。** 拒绝绝对路径、`..`、空名与含 NUL 的路径。
- **不执行下载内容。** 下载完成即结束：不解压、不打开、不运行。

---

## 已知限制

- 无法突破物理带宽、服务端按 IP 总量限速、传播时延下限。声称能突破的工具都是在别处动了手脚。
- `codeload.github.com` 的动态 zip **没有 `Content-Length` 也不支持 Range**，任何下载器都只能单线程，
  镜像也只能有限缓解；所以 `submit` 遇到 GitHub 仓库/归档链接会自动改用 repo 模式。
  Release 附件、raw 文件和 `blob/...` 单文件仍是普通 HTTP 下载。
- `repo` 模式未鉴权时 API 限额 60 次/小时（一次完整下载只需 2 次调用）；传 `--token` 或设
  `GITHUB_TOKEN` 可提到 5000/h。分支名带 `/` 时用 `--ref feat/x` 显式指定。
  git-lfs 指针文件会明确报错，submodule 会计入统计但不会下载。
- 连接数超过服务端阈值会触发 429/403，hauler 会退避重试，不会无限重试。
- 机械硬盘上高并发写入可能成为瓶颈，建议 SSD/NVMe。
- 对超大文件（>10 GB）做 SHA-256 校验需要额外的 CPU 时间。
- 镜像候选的可用性会随时间变化，原站始终作为最终回退，因此单个镜像失效不会导致任务失败。
- 不支持迅雷 `thunder://` 与 ed2k：迅雷的加速来自其闭源 P2SP 私有网络，没有公开协议可以实现。

---

## 从源码构建

需要 Rust 1.89+（标准库的 `File::lock` / `File::try_lock`）。

```bash
git clone https://github.com/rmbg58/hauler
cd hauler
cargo build --release            # target/release/hauler
```

国内网络建议先设 rustup 镜像，否则依赖拉取可能非常慢：

```bash
export RUSTUP_DIST_SERVER="https://mirrors.tuna.tsinghua.edu.cn/rustup"
export RUSTUP_UPDATE_ROOT="https://mirrors.tuna.tsinghua.edu.cn/rustup/rustup"
```

### 三种构建形态

| 形态 | 命令 | 体积 | 内容 |
|---|---|---|---|
| **默认（agent 用）** | `cargo build --release` | 约 5 MB | MCP + CLI + HTTP 内核 + `repo` |
| 含 GUI | `cargo build --release --features gui` | 约 15 MB | 额外有 `gui` 子命令 |
| 含 BitTorrent | `cargo build --release --features bt` | 约 10 MB | 额外支持 `magnet:` 与 `.torrent` |
| 全部 | `cargo build --release --features full` | 约 16 MB | `gui + bt` |

GUI 与 BitTorrent 都是可选 feature，agent 场景完全不编译这些依赖。`bt` 会引入几十个 crate，
首次编译约 10 分钟，所以不进默认构建。

运行时零外部依赖：TLS 用 rustls（无 OpenSSL），macOS 上只链接系统库。

---

## 开发

```bash
cargo test --release      # 78 项测试
```

其中若干项是**对着手写的 TCP 服务器**跑的，而不是 mock：截断的响应体、比申请范围更长的响应体、
传输中途更换的远端文件、不认 Range 的服务器、镜像是否收到了不该收到的请求头 ——
这些缺陷只在真实字节流里出现，mock 出来的"成功"没有意义。

```
src/
  engine.rs      分片调度、Range 下载、断点续传、完成判定
  repo.rs        GitHub tree API + 逐文件并行下载与校验
  repo_task.rs   把 repo 传输接入 submit/start/status 任务生命周期
  install.rs     一键注册到各类 agent
  mcp_server.rs  MCP stdio 服务（10 个工具）
  cli.rs         命令行与 JSON 输出
  gui.rs         egui 界面（可选 feature）
  bt.rs          BitTorrent 封装（可选 feature）
  mirrors.rs     镜像路由
  ratelimit.rs   进程级令牌桶
  settings.rs    默认下载目录 / 连接数 / 限速 / 主题
  model.rs       任务状态模型
  skill.md       安装时写入 agent 的 SKILL.md 模板
```

---

## 许可证

[MIT](LICENSE)
