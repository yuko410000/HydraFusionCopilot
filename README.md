# Copilot-Codex-Cli

在 Windows 终端或 VS Code **Agents** 窗口中使用同一个 Copilot Agent。选择 **ChatGPT** 模型时，由 Codex 的客户端库连接你授权的 ChatGPT 订阅。选择 **GitHub Copilot** 模型时，由官方 Copilot Runtime 使用 GitHub 订阅。

Copilot 负责读取和编辑文件、运行工具、申请权限、管理历史及压缩上下文。项目使用官方 SDK 的宿主推理接口，独立运行，无需安装自定义 VS Code 扩展、配置 BYOK 或替换系统里的 `copilot`。

这是面向 Windows x64 的独立开源项目，与 GitHub、Microsoft、OpenAI 均无隶属关系。V0.0.1 为试用版。发布包不包含 Copilot Runtime，使用前请确认账号具备相应访问权限。

## 快速开始

1. 从 [GitHub Releases](https://github.com/yuko410000/Copilot-Codex-Cli/releases) 下载 Windows x64 压缩包和 `SHA256SUMS.txt`，核对哈希，解压到独立目录。
2. 在解压目录中用 PowerShell 运行以下命令。安装脚本从 npm 下载固定版本的官方 Runtime，并分别校验压缩包和可执行文件。

```powershell
.\install-runtime.ps1
.\copilot-codex-cli.exe doctor
```

3. 切换到希望 Agent 工作的文件夹，再用可执行文件的完整路径启动。以下示例假设解压目录是 `C:\Tools\Copilot-Codex-Cli`。

```powershell
$cli = 'C:\Tools\Copilot-Codex-Cli\copilot-codex-cli.exe'
& $cli
```

首次运行时按提示选择订阅、完成官方登录。**ChatGPT 模式也需要 GitHub 登录**，因为执行任务的是官方 Copilot Runtime。它会检查登录状态、模型目录和访问策略。ChatGPT 使用独立的应用授权，不需要 API Key，也不读取 Codex 的登录文件。

### 在 VS Code 里用

在目标工作目录运行以下命令，保持终端打开。

```powershell
& $cli vscode
```

在支持 Agent Host 的 VS Code **Agents** 窗口选择 **Add WebSocket Host**，粘贴终端显示的本机地址。地址包含连接凭据，请勿截图或分享。选择 **Copilot-Codex**，打开模型菜单即可切换订阅、思考档位和受支持的上下文长度。缺少授权时，可在会话内输入 `/login chatgpt` 或 `/login copilot`。

**切换订阅会把当前会话可见的问答交给新订阅。** 若要隔离历史，请新建会话。操作仍受本地权限控制。默认需要审批，只有在信任工作目录和任务时才选择“允许全部”。强制审批和受保护路径仍然有效。

### 查看进展

- 模型返回的公开思考摘要在原生思考区展示。摘要的语言和详细程度取决于模型。工具生成时显示大小和耗时，执行后显示结果和执行时间。
- VS Code 的 `chat.responseStats` 设为 `progressWithMessage`，`chat.responseStatsTokens` 设为 `speed` 可查看最近一次已结算调用的速度。模型尚未返回用量时，事件流的字节数不能换算成令牌数。
- `/usage` 显示输入、输出、推理、耗时和最近请求明细。`/cache` 查看真实缓存读取量及前缀变化。`/context` 查看上下文。`/compact` 请求 Copilot 压缩，可能消耗当前订阅额度。
- 上下文圆圈优先采用 Copilot 当前会话的统计。尚未收到统计时，使用最近一次主模型的输入和输出。多次调用的累计用量包含重复历史，单独保留在本轮统计和 `/usage` 中。
- ChatGPT 的工具往返优先使用 Codex 的加密 WebSocket 连接。`/usage` 标明增量或完整发送、输入条目数和编码后的请求大小。上传量、缓存读取和上下文占用是三个不同的指标。
- 如果订阅流中断并提示已保留会话，请先核对文件，再在原会话发送“继续”。Copilot 会恢复已完成的工具历史。客户端不会自动重发中断的模型请求。

### 终端命令

| 操作 | 用法 |
| --- | --- |
| 查看命令 | `/help` |
| 切换订阅 | `/provider chatgpt` 或 `/provider copilot` |
| 列出模型、选择模型 | `/model` 或 `/model <ID>` |
| 设置当前会话 | `/effort medium`、`/context 272k`、`/context max` |
| 附加图片 | `/image <本地路径>` |
| 查看和恢复 | `/sessions`，下次启动用 `--resume <ID>` |
| 新会话、退出 | `/new`、`/quit` |
| 查看登录、清除本应用的 ChatGPT 授权 | `& $cli status`、`& $cli logout` |
| 核查上游版本 | `& $cli upstream versions`、`& $cli upstream check` |

`& $cli --provider copilot --version` 可将后续参数原样传给原版 Copilot。普通交互会话直接启动即可。

## 额度、数据和限制

ChatGPT 请求会使用套餐或适用积分。参阅 [OpenAI 的套餐共享说明](https://help.openai.com/en/articles/20001542-using-your-chatgpt-plan-in-other-apps-and-sites) 和[用量设置](https://chatgpt.com/settings/usage)。模型列表、档位、应用限额和共享资格由服务提供方决定。GitHub 模式适用 GitHub 的计费规则。

默认不限制模型轮数、进程请求数或普通任务的总时长。由 Copilot 和模型决定何时完成，长任务可能继续消耗积分。可手动停止，或按需用 `--limit` 设置进程级 ChatGPT 请求预算，工具回传和压缩也会计入。网络空闲超时及授权检查仍生效。遇到额度错误会暂停新的订阅请求，不自动切到另一家服务。中止请求后已执行的文件操作仍会保留。

请在合适的工作目录启动。问题、附件、工具说明和执行结果可进入当前订阅的模型上下文。本应用在 `%LOCALAPPDATA%\Copilot-Codex-Cli` 保存受 Windows 用户保护的授权和会话记录。官方 Copilot Runtime 还会按自身规则保存原生会话。`C3_HOME` 只改变本应用的数据目录。

## 开发

准备 Git、适配 Windows x64 的 Rust 1.99 或更高版本、C/C++ 工具链、CMake、Ninja、NASM。打包还需要 Node.js。建议使用较短的目录路径。

```powershell
.\scripts\bootstrap.ps1
cargo build --locked --release
cargo test --locked
.\target\release\copilot-codex-cli.exe doctor
```

首次引导会获取并核对两份上游源码、应用最小补丁及安装独立 Runtime。默认单元测试无需登录和付费推理。需要外部账户的验证须明确启用。

本地实验分支提供 [Fusion 订阅预览和验证记录](docs/FUSION-PROBE.md)。启用 `fusion-preview` 构建后，CLI 和 VS Code 模型菜单会按账号能力提供 Fusion High 或 Max。试用默认优先选择 High，保留原生多模型协作的机会。High 可用时还提供 **Fusion · 仅 GPT（严格）**，检查整份原生方案，包括备用和条件修复型号。若方案超出订阅名单且尚未执行，可在另一个已开放档位重排一次。追问优先沿用 SDK 当前档位，长会话支持原生自动压缩和 `/compact`。选择这些实验档位时，GitHub 会收到用于编排的问题和相关历史问题，实际推理只允许当前 ChatGPT 订阅中匹配的 GPT。遇到无法执行的方案，任务可能失败。默认构建和已发布的 V0.0.1 不启用该功能。

在 Fusion 单模型回答后，若 GitHub 预留了可执行的多模型方案，可以在原会话输入 `/escalate` 发起复审。收到提示后也可直接追问。只有主动复审才会为该升级额外使用订阅额度。条件修复不可用时，High 或 Max 可以在原会话请 GitHub 重新编排，并通过 SDK 附件将已核对的公开审查意见交给接续模型。`/usage` 显示实际执行的阶段、模型和缓存用量。

[设计与数据流](docs/Copilot-Codex-Cli-V0.0.1.md) · [兼容范围和排错](docs/COMPATIBILITY.md) · [上游版本与升级](docs/UPSTREAM.md) · [第三方声明](THIRD_PARTY_NOTICES.md) · [MIT 许可](LICENSE)
