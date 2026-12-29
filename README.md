# HydraFusionCopilot

[![Release V0.0.2](https://img.shields.io/badge/release-V0.0.2-2563eb)](https://github.com/yuko410000/HydraFusionCopilot/releases/tag/V0.0.2)
[![Windows x64](https://img.shields.io/badge/Windows-x64-0078d4)](docs/COMPATIBILITY.md)
[![Linux x64](https://img.shields.io/badge/Linux%20%2F%20WSL2-x64-1793d1)](#linux-x64-和-wsl2)
[![License: MIT](https://img.shields.io/badge/license-MIT-15803d)](LICENSE)

**在 VS Code 的 Copilot 会话中使用自己的 ChatGPT 订阅运行 GPT。** Copilot 继续管理工具、审批、会话历史和上下文压缩。也可在 Windows 或 Linux 终端独立使用。

[下载 Windows x64](https://github.com/yuko410000/HydraFusionCopilot/releases/download/V0.0.2/HydraFusionCopilot-V0.0.2-windows-x64.zip) · [下载 Linux x64](https://github.com/yuko410000/HydraFusionCopilot/releases/download/V0.0.2/HydraFusionCopilot-V0.0.2-linux-x64.tar.gz) · [本版说明](docs/RELEASE-V0.0.2.md) · [更新日志](CHANGELOG.md) · [兼容与排错](docs/COMPATIBILITY.md) · [设计与数据流](docs/HydraFusionCopilot.md)

| 使用方式 | 如何开始 |
| --- | --- |
| VS Code 原生 Copilot（推荐） | 配置一次 `vscode setup`，在 **Agents → Copilot** 选择 GPT 或账号已开放的 **Fusion High / Max**。无需另开端口或添加 BYOK 模型组。 |
| 独立终端 | 在项目目录启动程序，使用 `/provider` 切换订阅，使用 `/usage` 查看用量。 |
| 独立 WebSocket Host | 运行 `vscode`，再从 Agents 窗口连接本机地址。适合需要在同一会话切换订阅的用户。 |

原生入口只显示 Copilot 和 ChatGPT 订阅共同支持的 GPT。GPT 推理由 Codex 官方 Rust 客户端库连接你授权的 ChatGPT 订阅；型号不可用、授权失效或额度不足时会报错，不改用 GitHub 计费。单独选择 Claude、Gemini 等仍用原提供商。本程序不读取 Codex CLI 的登录信息。

这是独立开源项目，与 GitHub、Microsoft、OpenAI 均无隶属关系。使用前请确认组织策略允许第三方模型。模型请求会消耗相应订阅额度；[了解数据流与限制](#额度数据和限制)。

## 快速开始

需要可用的 GitHub Copilot 和 ChatGPT 授权。若 Agent Host 在 Linux 上运行，请看 [Linux x64 和 WSL2](#linux-x64-和-wsl2)。以下 Windows x64 步骤需要 PowerShell。原生入口还需要 VS Code 支持实验设置 `chat.agentHost.copilot.runtimePath`。不支持时可使用独立入口。

**1. 下载并校验。** 将 [Windows x64 ZIP](https://github.com/yuko410000/HydraFusionCopilot/releases/download/V0.0.2/HydraFusionCopilot-V0.0.2-windows-x64.zip) 和 [SHA256SUMS.txt](https://github.com/yuko410000/HydraFusionCopilot/releases/download/V0.0.2/SHA256SUMS.txt) 保存到同一目录。不要下载 GitHub 自动生成的源代码压缩包来安装。在下载目录打开 PowerShell：

```powershell
$zip = 'HydraFusionCopilot-V0.0.2-windows-x64.zip'
$hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
if ((Get-Content -Raw -LiteralPath .\SHA256SUMS.txt).Trim() -ne "$hash  $zip") {
    throw 'SHA-256 mismatch'
}
```

**2. 安装并检查。** 校验通过后，将 ZIP 解压到一个新的固定目录。在解压目录打开 PowerShell。安装脚本单独下载并校验官方 Copilot Runtime，不覆盖已有的 VS Code、Copilot CLI 或 Codex。

```powershell
.\install-runtime.ps1
$cli = (Resolve-Path .\HydraFusionCopilot.exe).Path
& $cli doctor
```

安装器默认使用脚本旁的 `runtime` 目录；显式传入 `-Destination` 时，相对路径以当前 PowerShell 文件系统位置为准。离线安装可用 `-Archive` 指定本地官方压缩包，包括指向本机目录的 FileSystem PSDrive 路径。哈希校验和解包使用同一个解析后的文件路径，仍会校验归档和程序。

**3. 配置 VS Code 原生入口。** 如果只使用独立终端或 WebSocket Host，可跳过这一步。[源码构建](#开发)用户先设置 `$cli = (Resolve-Path .\target\release\HydraFusionCopilot.exe).Path`。

```powershell
& $cli vscode setup
```

首次按浏览器提示授权 ChatGPT。程序读取可用模型并显示配置，**不会自动改写 VS Code 用户文件**。

1. 将输出的 `chat.agentHost.copilot.runtimePath` 合并到 VS Code **用户** `settings.json`，不要放进工作区。它应为本程序的绝对路径。
2. 重启 VS Code，按原生要求登录 GitHub。在本机 **Agents** 窗口中选择 **Copilot**，再直接选择 GPT 型号或 **Copilot Fusion → High**。无需配置自定义模型组、API Key 或端口，不需要另开终端。普通 Auto / Standard 不保证选择 GPT。

## Linux x64 和 WSL2

根据 **Agent Host 所在系统**选包。仅在 WSL 打开终端不会改变 Windows 本地宿主。Linux 版面向 GNU/Linux x86-64（Ubuntu 22.04、OpenSSL 3），不使用 Windows `copilot.exe`。需要 Bash、curl、tar、coreutils。WSL2 需要启用 Windows 互操作并挂载 `/mnt/c`；普通 Linux 需要 `libsecret-tools`、已解锁的 Secret Service 和会话 D-Bus，图形登录还需 `xdg-utils`。

下载 [Linux x64 tar.gz](https://github.com/yuko410000/HydraFusionCopilot/releases/download/V0.0.2/HydraFusionCopilot-V0.0.2-linux-x64.tar.gz) 和[同名 `.sha256` 文件](https://github.com/yuko410000/HydraFusionCopilot/releases/download/V0.0.2/HydraFusionCopilot-V0.0.2-linux-x64.tar.gz.sha256) 后，在下载目录执行（也可[从源码构建](#开发)）：

```bash
(
  set -e
  pkg=HydraFusionCopilot-V0.0.2-linux-x64.tar.gz
  sha256sum -c "$pkg.sha256"
  mkdir -p "$HOME/.local/opt"
  mkdir "$HOME/.local/opt/hydra"
  tar -xzf "$pkg" -C "$HOME/.local/opt/hydra"
  cd "$HOME/.local/opt/hydra"
  bash install-runtime.sh
  ./HydraFusionCopilot doctor
  ./HydraFusionCopilot vscode setup
)
```

离线安装可用 `bash install-runtime.sh --archive /path/to/copilot-linux-x64-1.0.129.tgz`。在 Linux 端独立登录，不复用 Windows 的账号文件。WSL 通过 Windows 默认浏览器确认；无桌面的 Linux 需要交互终端，浏览器必须能访问回调端口。

- **本地 Linux 桌面**：把第一段 `chat.agentHost.copilot.runtimePath` 合并到 VS Code 用户设置。
- **WSL / SSH 远程 Agent Host**：在 Agents 中选中该宿主的会话，执行 **Open Host Settings**，将第二段 `runtimePath` 合并到宿主根配置，例如 `{"runtimePath":"/home/me/.local/opt/hydra/HydraFusionCopilot"}`。不要把 Windows 路径或 `~` 写进去。普通 Remote Settings 不会把本地专用设置同步到远程宿主。重新启动该宿主，核对日志里的 `[Copilot] Using configured runtime path:`。入口取决于 VS Code 版本，详见[兼容与排错](docs/COMPATIBILITY.md)。

## 在 VS Code 中选择模型

**原生 Fusion**：默认构建即可使用，建议先选 High。GitHub 收到用于编排的问题和相关历史问题，原生 Runtime 决定单模型回答还是多模型起草、审查和按需修复。每次实际推理都消耗 ChatGPT 订阅额度。审查期间发送的「引导」若被 Runtime 安排为下一轮，上一轮完成后即可正常路由，不必等待会话空闲。

Hydra 核对原始方案和 Runtime 补充的目标。原生 Fusion 允许顶层列出未使用的 Claude 备用模型，但不会调用它；主模型、审查、修复、追问和升级等仍须是双方目录都支持的 GPT。若原始方案越界且尚未开始推理，仅允许 Runtime 为本轮明确指定的合规 GPT 单模型继续。此时会提示**未执行 Fusion 审查**，不改写原方案、不换档、不重发问题。未确认可用 GPT、网络失败或方案损坏时仍会停止。[验证记录和离线回放](docs/FUSION-PROBE.md)

**上下文大小**：展开原生型号右侧的菜单选择大小。比如订阅为 GPT-6.3 Astra 提供 272K 和 872K 时，长档最多使用 872K，不会按照 GitHub 目录的 1.05M 发送。窗口包含输出预留，实际输入预算较小。菜单里其他 GitHub 标记来自 Copilot 的模型目录，不代表 ChatGPT 的用量或余额。

### 执行身份（可选）

如需让模型知道本次调用的型号和分工，在 **Agent Host 所在系统**运行 `.\HydraFusionCopilot.exe vscode identity full`（Windows）或 `./HydraFusionCopilot vscode identity full`（Linux / WSL）。这会把当前请求的身份附在原有指令后，不要求模型在每次回答里自报身份。

| `vscode identity` 子命令 | 作用 |
| --- | --- |
| `show` 或不带参数 | 查看当前模式和配置路径 |
| `off` | 不添加身份（项目默认） |
| `model` | 仅提供本次请求的 GPT 型号 |
| `full` | 普通 GPT 仍只提供型号；原生 Fusion 还提供 OpenAI、Copilot Fusion、High / Max 和当前角色（如 `judge`、`repair`、`subagent`） |

设置保存在 Hydra 数据目录的 `vscode/execution-identity.json`，例如 `{"mode":"full"}`。Windows 和 WSL 分别配置，下一次原生 GPT 推理生效。标注会增加少量输入 Token，不增加推理次数，也不修改 GitHub 编排请求、原生会话历史或非 GPT 请求。标注使用请求的实际型号，不是界面别名或备用名单，也不能证明服务端内部使用的模型版本。

### Fusion 分流（可选）

Windows 和 Linux / WSL 可分别设置原生 Fusion 的编排出口。默认只分流 GitHub `POST /model/fusion`，可选让 Copilot 共享模型目录也走同一出口。不改变 ChatGPT 推理、普通模型推理或 Git 操作的出口。在 **Agent Host 所在系统**运行 `.\HydraFusionCopilot.exe vscode fusion-proxy show` 或 `./HydraFusionCopilot vscode fusion-proxy show`，查看配置来源、文件位置和当前模式。

把 `show` 换为下列任一命令，或直接编辑输出路径的 JSON 文件。新版程序会在下次编排或目录请求时重读配置，无需重新授权，不改变已经发出的请求。

| 命令 | 等价的 JSON 配置 | 行为 |
| --- | --- | --- |
| `off` | `{"mode":"sdk"}` | 关闭专用分流，跟随 SDK 默认网络设置 |
| `direct` | `{"mode":"direct"}` | 不使用应用层代理，仍受系统 VPN / TUN 和路由影响 |
| `set socks5h://127.0.0.1:7890` | `{"mode":"proxy","url":"socks5h://127.0.0.1:7890"}` | 指定代理地址，也支持 `http://`、`https://` |
| `mixed` | `{"mode":"mixed"}` | 从宿主的 HTTP 代理取主机和端口，改用 SOCKS5h |
| `mixed 7890` | `{"mode":"mixed","port":7890}` | 同上，但端口必须是 7890；适合网关可能变化的 WSL |

**目录与编排使用同一出口**：在 `direct`、`set` 或 `mixed` 后加 `--include-catalog`，例如 Windows 的 `set socks5h://127.0.0.1:7890 --include-catalog`、WSL 的 `mixed 7890 --include-catalog`（等价于 `{"mode":"mixed","port":7890,"include_catalog":true}`）。重新执行相同命令但不加此参数即可恢复仅编排分流。

目录可能在选模型前就已缓存。切换目录出口后，重启对应的 Agent Host 刷新。该目录也用于普通 Copilot 会话，因此可选型号可能变化。配置错误或代理不可用时会报错，不自动换出口。代理规则决定实际出口，不能保证 GitHub 选择特定模型。详见[配置要求、旧版兼容与排错](docs/COMPATIBILITY.md#fusion-分流)。

### Standard / Fast

在 **Copilot** 栏展开支持速度选择的模型。首次默认 **Standard**，Fast 可能消耗更多订阅额度。旧版升级后，请用原来的账号、`--pool` 和 `--limit` 参数重新运行 `vscode setup` 刷新目录，再重启 VS Code。

| 入口 | 原生菜单 |
| --- | --- |
| GPT-6.3 Astra 等 GPT | 思考强度、上下文大小、Standard / Fast。保留双方目录都支持的强度，包括可用的 Max。 |
| **HydraFusion · GPT** | High / Max、Standard / Fast。这里的强度控件代表 **GitHub 编排档位**，不改变起草、审查和修复各自的思考强度。 |
| 原生 Copilot Fusion | 保留原入口，使用 Standard。 |

**Fast 是请求偏好，不是加速保证。** 仅当订阅目录声明支持时才提供 Fast。上游实际使用 Standard 或未确认 Fast 时，Hydra 会保留回答并在本轮提示，不重试、不自动改变下一轮偏好。Fusion 中不支持 Fast 的阶段单独使用 Standard 并提示。后台摘要、上下文压缩和子代理不继承 Fast。[真实验证记录](docs/FUSION-PROBE.md#fast-请求与真实服务档位)

### 升级与停用

**升级**：保留原安装目录，将新版解压到新目录，再按[快速开始](#快速开始)安装 Runtime、检查并刷新 `runtimePath`。若曾指定 `--account`、`--pool` 或 `--limit`，请沿用这些参数。首次从 0.0.1 升级时需要重新授权，不要手动复制登录文件。

若旧会话仍指向手动注册的 `Hydra-chatgpt` 分组，请重新选择 **Copilot** 栏的原生 GPT。确认新版可用后，可删除该自定义组及其本机密钥。若之前仅为本程序启用了 `chat.agentHost.byokModels.enabled` 和 `chat.agentHost.byokModels.directEndpoints.enabled`，可恢复原值。

可用 `& $cli --pool <模型ID> --limit 20 vscode setup` 限定 GPT 型号、设置每个启动进程的订阅请求预算。更换账号或刷新模型时，重新运行 setup 并重启 VS Code。

**恢复原版**：清除 `chat.agentHost.copilot.runtimePath` 并重启，重新选择原版模型。使用 `& $cli logout` 可单独撤销本应用的 ChatGPT 授权。

## 独立终端和 WebSocket Host（可选）

在目标目录直接运行 `& $cli` 进入终端会话。此入口和独立 Host 使用本项目的 SDK 宿主推理接口，ChatGPT 模式还需要 GitHub 登录以检查 Runtime 模型目录与策略。下列斜杠命令、订阅切换和用量展示适用于独立入口，**不替换原生 VS Code 的命令和统计**。

在目标工作目录运行以下命令，保持终端打开。

```powershell
& $cli vscode
```

在支持 Agent Host 的 VS Code **Agents** 窗口选择 **Add WebSocket Host**，粘贴终端显示的本机地址。地址包含连接凭据，请勿截图或分享。选择 **HydraFusionCopilot**，打开模型菜单即可切换订阅、思考档位和受支持的上下文长度。缺少授权时，可在会话内输入 `/login chatgpt` 或 `/login copilot`。

**切换订阅会把当前会话可见的问答交给新订阅。** 若要隔离历史，请新建会话。操作仍受本地权限控制。默认需要审批，只有在信任工作目录和任务时才选择“允许全部”。强制审批和受保护路径仍然有效。

独立终端和 Host 的选项问题可填写编号或选项原文，数字优先按编号解释。只允许选择时，终端会明确提示无效回答未提交；Host 会关闭已提交的卡片并提供新卡片重填，不重置原有的 10 分钟时限。回答问题不代替同轮的工具审批。

### 查看进展

- 模型返回的公开思考摘要在原生思考区展示。摘要的语言和详细程度取决于模型。工具生成时显示大小和耗时，执行后显示结果和执行时间。
- VS Code 的 `chat.responseStats` 设为 `progressWithMessage`，`chat.responseStatsTokens` 设为 `speed` 可查看最近一次已结算调用的速度。模型尚未返回用量时，事件流的字节数不能换算成令牌数。
- `/usage` 显示输入、输出、推理、耗时和最近请求明细。`/cache` 显示最近完成请求的缓存与前缀，并从本轮保留的最近 8 份报告中显示最后一笔未完成请求实际报告的缓存量，不推断其前缀。`/context` 查看上下文。`/compact` 请求 Copilot 压缩，可能消耗当前订阅额度。
- 上下文圆圈优先采用 Copilot 当前会话的统计。尚未收到统计时，使用最近一次主模型的输入和输出。多次调用的累计用量包含重复历史，单独保留在本轮统计和 `/usage` 中。
- ChatGPT 的工具往返优先使用 Codex 的加密 WebSocket 连接。`/usage` 标明增量或完整发送、输入条目数和编码后的请求大小。上传量、缓存读取和上下文占用是三个不同的指标。
- 如果订阅流中断并提示已保留会话，请先核对文件，再在原会话发送“继续”。Copilot 会恢复已完成的工具历史。客户端不会自动重发中断的模型请求。

### 终端命令

| 操作 | 用法 |
| --- | --- |
| 查看命令 | `/help` |
| 切换订阅 | `/provider chatgpt` 或 `/provider copilot`。原型号下架时用 `/provider <订阅> <模型 ID>` 明确重选，不会自动发送消息 |
| 列出模型、选择模型 | `/model` 或 `/model <ID>` |
| 设置当前会话 | `/effort medium`、`/context 272k`、`/context max` |
| 附加图片 | 启动时用 `--image <本地路径>`，或交互时用 `/image <本地路径>`。新会话未指定型号时，选当前订阅首个支持图片的模型；恢复时只检查所选型号，不自动换型。发送或 `/clear-images` 后可改选纯文字模型，`--pool` 仍然有效 |
| 查看和恢复 | `/sessions`，下次启动用 `--resume <ID>`；按加锁后的最新设置恢复。若恢复期间订阅改变，停止发送并提示重新打开。原模型下架时用 `--resume <ID> --model <新模型 ID>` |
| 发送斜杠开头的文字 | 交互终端中输入 `//compact` 会发送普通文本 `/compact`，不会执行压缩 |
| 新会话、退出 | `/new`、`/quit` |
| 查看登录、清除本应用的 ChatGPT 授权 | `& $cli status`、`& $cli logout` |
| 核查上游版本 | `& $cli upstream versions`、`& $cli upstream check` |

`& $cli --provider copilot --version` 可将后续参数原样传给原版 Copilot。普通交互会话直接启动即可。

## 额度、数据和限制

终端 `sessions` 子命令按创建会话的 ChatGPT 账号筛选，显示当前所选模型。已切到 GitHub Copilot 的会话显示 Copilot 思考档位和轮数，不沿用 ChatGPT 的窗口或请求数。仅打开已有会话再退出，不会改变无 ID 的 `usage` 所选记录。

ChatGPT 请求会使用套餐或适用积分。参阅 [OpenAI 的套餐共享说明](https://help.openai.com/en/articles/20001542-using-your-chatgpt-plan-in-other-apps-and-sites) 和[用量设置](https://chatgpt.com/settings/usage)。模型列表、档位、应用限额和共享资格由服务提供方决定。GitHub 模式适用 GitHub 的计费规则。

默认不限制模型轮数、进程请求数或普通任务的总时长。由 Copilot 和模型决定何时完成，长任务可能继续消耗积分。可手动停止，或按需用 `--limit` 设置进程级 ChatGPT 请求预算，工具回传和压缩也会计入。网络空闲超时及授权检查仍生效。遇到额度错误会暂停新的订阅请求，不自动切到另一家服务。中止请求后已执行的文件操作仍会保留。

若已确认工具执行完成，但继续请求被本进程的 `--limit` 拦截，程序会保留原生会话并标记本轮未完成。可用新进程 `--resume <ID>` 打开后自行继续，不会撤回工具操作、退还已用预算或自动重试。

如果套餐共享额度受限，请先核对用量。额度恢复后，原生入口需完全退出并重启 VS Code，独立终端和 WebSocket Host 可输入 `/reconnect`。解除暂停不会自动重发之前的消息，也不会重置进程的 `--limit` 计数。

问题、附件、工具说明和执行结果可进入所选模型的上下文。切换模型前请确认现有历史适合发送给新的提供商。原生入口按实际模型分流，Copilot 的后台任务或子代理如果请求 GPT，也会使用 ChatGPT 订阅。应用在 `%LOCALAPPDATA%\HydraFusionCopilot` 保存受 Windows 用户保护的授权、订阅模型目录和独立入口的会话记录。原生会话由 VS Code 和 Copilot 管理。`C3_HOME` 只改变本应用的数据目录；若使用它，setup 与启动 VS Code 的环境必须一致。

## 开发

准备 Git、对应平台的 Rust 1.99 或更高版本、C/C++ 工具链、CMake、Ninja、NASM。打包还需要 Node.js。建议使用较短的目录路径。Linux 还需 `pkg-config` 和 `libssl-dev`，推荐在 Linux 文件系统中构建：

```bash
bash scripts/bootstrap.sh
cargo build --locked --release
./target/release/HydraFusionCopilot doctor
cargo test --locked
bash scripts/package.sh
```

Windows：

```powershell
.\scripts\bootstrap.ps1
cargo build --locked --release
cargo test --locked
.\target\release\HydraFusionCopilot.exe doctor
```

首次引导会获取并核对两份上游源码、应用最小补丁及安装独立 Runtime。默认单元测试无需登录和付费推理。需要外部账户的验证须明确启用。详见[上游锁定、构建与验证](docs/UPSTREAM.md)。

**独立 CLI 和 WebSocket Host** 的 [Fusion 订阅预览](docs/FUSION-PROBE.md) 仍需启用 `fusion-preview`，与 VS Code 原生入口分开。High 可用时还提供 **Fusion · 仅 GPT（严格）**，若方案超出订阅名单且尚未执行，可在另一个已开放档位重排一次。追问优先沿用 SDK 当前档位，长会话支持原生自动压缩和 `/compact`。

在 Fusion 单模型回答后，若 GitHub 预留了可执行的多模型方案，可以在原会话输入 `/escalate` 发起复审。收到提示后也可直接追问。复审派发前取消或被本地暂停拦截，原会话、历史和模型选择未变时可手动再试；已派发的邀约不能重复使用。只有主动复审才会为该升级额外使用订阅额度。条件修复不可用时，High 或 Max 可以在原会话请 GitHub 重新编排，并通过 SDK 附件将已核对的公开审查意见交给接续模型。`/usage` 显示实际执行的阶段、模型和缓存用量。

## 反馈与贡献

欢迎提交 [Issue](https://github.com/yuko410000/HydraFusionCopilot/issues) 或 Pull Request。报告问题时请附上 `--version`、使用入口、复现步骤和脱敏后的错误信息。请勿上传令牌、连接地址、完整会话或授权文件。提交代码前请运行 `cargo fmt --check` 和 `cargo test --locked`，并为行为变化补充针对性测试。

## 许可

HydraFusionCopilot 的原创代码采用 [MIT 许可证](LICENSE)。第三方组件保留各自许可，详见[第三方声明](THIRD_PARTY_NOTICES.md)。官方 Copilot Runtime 不包含在 ZIP 中，单独下载并适用发布者的条款。
