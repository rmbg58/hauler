# 构建与发布

## 环境

Rust 1.75 或更新。国内网络建议先设 rustup 镜像，否则依赖拉取可能非常慢：

```bash
export RUSTUP_DIST_SERVER="https://mirrors.tuna.tsinghua.edu.cn/rustup"
export RUSTUP_UPDATE_ROOT="https://mirrors.tuna.tsinghua.edu.cn/rustup/rustup"
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
```

## 构建

```bash
cargo build --release                 # agent 版（默认）
cargo build --release --features gui  # + 原生 GUI
cargo build --release --features bt   # + 磁力 / BitTorrent
cargo build --release --features full # 全部
cargo test --release
```

`[profile.release]` 已配置 `opt-level=3`、`lto=fat`、`codegen-units=1`、`panic=abort`、`strip=true`。

## 体积与编译时间

| 形态 | 体积 | 首次编译 | 依赖规模 |
|---|---|---|---|
| 默认 | 4.4 MB | ~35 s | tokio + reqwest(rustls) + clap + rmcp |
| `gui` | 9.2 MB | ~2 min | 额外 eframe + egui + wgpu |
| `bt` | 9.6 MB | ~10 min | 额外 librqbit（几十个 crate） |
| `full` | ~13 MB | ~10 min | 两者之和 |

运行时零外部依赖：TLS 用 rustls（无 OpenSSL），macOS 上只链接系统库（libSystem / libiconv）。

## 平台矩阵

CI 配置在 `.github/workflows/release.yml`：push `v*` tag 后自动构建五个平台，产出二进制与
`.sha256`，并创建 GitHub Release。

| 平台 | target | 构建方式 |
|---|---|---|
| macOS Apple Silicon | `aarch64-apple-darwin` | `macos-latest` 原生 |
| macOS Intel | `x86_64-apple-darwin` | `macos-latest` 交叉 |
| Linux x86_64 (glibc) | `x86_64-unknown-linux-gnu` | `ubuntu-latest` |
| Linux x86_64 (静态 musl) | `x86_64-unknown-linux-musl` | `clux/muslrust` 容器 |
| Windows x86_64 | `x86_64-pc-windows-msvc` | `windows-latest`（MSVC 已预装） |

### Windows

`x86_64-pc-windows-msvc` 是 Rust 一级支持目标，`windows-latest` 已预装 MSVC 工具链，CI 直接构建。
在 macOS/Linux 上无法直接编 MSVC 版（缺链接器），需要时用 GNU 版（`x86_64-pc-windows-gnu` + mingw-w64），
但推荐走 CI。

### Linux 静态 musl

因为 TLS 走 rustls，静态编译不需要处理 OpenSSL：

```bash
docker run --rm -v "$PWD":/volume -w /volume clux/muslrust:stable \
  cargo build --release --target x86_64-unknown-linux-musl
```

静态版在没有 glibc 的发行版（Alpine、scratch 容器）上可以直接运行。

## 图标

`assets/logo.svg` 是唯一源文件，其余位图与 `.ico` 都是派生产物，改图形后重新生成：

```bash
./scripts/make-icons.sh    # 需要 rsvg-convert 与 python3 + Pillow
```

- `assets/logo-16.svg` 是 16 px 专用版：三道箭头在这个尺寸会糊成一条虚线，所以重画成两道更粗的。
- `assets/icon-128.rgba` 是裸 RGBA，供 `gui` feature 编译进二进制（避免为了画窗口图标引入 PNG 解码器）。
- `assets/hauler.rc` + `build.rs` 只对 Windows 目标生效，给 exe 嵌入图标与版本信息。

不要直接编辑 PNG 或 `.ico`，它们会在下一次重建时被覆盖。

## macOS .app

完整版可以打成一个可双击的 bundle（不需要 Xcode，只用系统自带的 `iconutil` 与 `codesign`）：

```bash
cargo build --release --features full
./scripts/pack-macos-app.sh                      # 装到 ~/Applications
./scripts/pack-macos-app.sh --out /Applications  # 装到系统级
```

wrapper 里有两处是必须的，不是可选优化：

- 无子命令时二进制打印帮助，但双击图标的意思是"打开窗口"，所以 wrapper 固定追加 `gui`；
- 从 Finder 启动时工作目录是 `/`，默认的 `./downloads` 建不出来，所以 `--dir` 显式钉死（默认 `~/Downloads/hauler`，可用 `--work-dir` 改）。

图标单独处理：macOS 的图标惯例是内容不铺满画布，所以 `logo-512.png` 会缩到 824/1024 再居中，否则并排系统图标时显大。

## 发布流程

```bash
# 1. 更新 Cargo.toml 版本号与 CHANGELOG.md
# 2. 打 tag 并推送，CI 自动构建 + 发布
git tag v0.2.0
git push origin v0.2.0
```

CI 跑完后 `scripts/install.sh` 与 `scripts/install.ps1` 立刻可用 —— 它们指向
`releases/latest/download/<asset>`，不需要更新任何 URL。

## 文档截图

GUI 截图由调试构建内置的离屏钩子产出（release 不含）：

```bash
HAULER_SNAPSHOT=/tmp/shot.raw HAULER_SNAPSHOT_ADV=1 cargo run --features gui -- gui
# 渲染若干帧后把帧缓冲（w, h, RGBA）dump 到文件并退出
```

抓帧走渲染器而不是窗口服务器，因此不依赖屏幕是否唤醒、是否解锁。
（`screencapture -l <window-id>` 在锁屏时会返回锁屏前最后一帧，看起来像界面冻住了，其实只是合成器不再更新。）
