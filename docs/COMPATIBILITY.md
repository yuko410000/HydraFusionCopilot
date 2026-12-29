# HydraFusionCopilot 兼容范围和排错

本版面向 Windows x64 和 GNU/Linux x64（含 WSL2）。支持 VS Code 原生 Copilot、独立终端和 WebSocket Host。程序不修改原版 Copilot、Codex、系统 PATH 或 VS Code 用户设置。

## Linux 和 WSL2

请在实际运行 Agent Host 的发行版内[安装和配置](../README.md#linux-x64-和-wsl2)。WSL 工作区、远程扩展宿主和远程 Agent Host 不是同一概念。VS Code 1.151.1 的 `chat.agentHost.copilot.runtimePath` [只转发给本地宿主](https://github.com/microsoft/vscode/blob/5333c1dd678257d8b3d71cbd683e0923ad2d3d0d/src/vs/platform/agentHost/common/agentHostConfigurationSync.ts#L124)。远程会话需要支持 [Open Host Settings](https://github.com/microsoft/vscode/blob/5333c1dd678257d8b3d71cbd683e0923ad2d3d0d/src/vs/sessions/contrib/providers/agentHost/browser/agentHostSettings.contribution.ts#L61) 和宿主的 `runtimePath` 字段；若不提供，请使用独立终端或 WebSocket Host。清空该字段并重启宿主可恢复内置 Runtime。

Linux 默认数据目录是 `${XDG_DATA_HOME:-$HOME/.local/share}/HydraFusionCopilot`。设置 `C3_HOME` 时必须是绝对路径，终端和宿主需指向同一目录。授权、模型快照和独立会话通过 AES-256-GCM 加密。`key.v1` 只保存 WSL 的 Windows 用户 DPAPI 密文或普通 Linux 的密钥环条目标识。两种后端都不回退到明文。不要只复制账号文件、删除密钥或让 Windows 和 Linux 共用同一数据目录。

| 现象 | 检查方法 |
| --- | --- |
| WSL 无法解锁或打开浏览器 | 确认当前 Windows 用户、WSL 互操作、`/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe` 和 localhost 转发可用。VS Code Server 进程也需要互操作权限。 |
| 无法访问 Linux 密钥环 | 确认 `/usr/bin/secret-tool` 已安装，且终端和宿主能访问同一个已解锁的 Secret Service。无会话总线的 SSH 环境不能仅靠安装命令行工具解决。 |
| Runtime 无法执行 | 在 Linux 文件系统解压，确认程序和 `runtime/copilot` 具有执行权限且目录未挂载 `noexec`。运行 `bash install-runtime.sh` 和 `./HydraFusionCopilot doctor`。使用自定义 Cargo 输出目录时，安装器可用 `--destination` 在程序旁创建 `runtime`。 |

## Fusion 分流

用于 VS Code 原生 Fusion 编排及可选的 Copilot 模型目录。[命令与 JSON 对照](../README.md#fusion-分流可选)。`vscode fusion-proxy` 和 `vscode fusion-proxy show` 都只读本地配置，不发请求、不测试连通性。配置按 Hydra 数据目录保存，不按工作区或账号保存：

- Windows：`%LOCALAPPDATA%\HydraFusionCopilot\vscode\fusion-proxy.json`
- Linux / WSL：`${XDG_DATA_HOME:-$HOME/.local/share}/HydraFusionCopilot/vscode/fusion-proxy.json`
- 设置 `C3_HOME` 时改用该目录下的 `vscode/fusion-proxy.json`，要与运行中的宿主一致。

优先读取 JSON；仅在它不存在时，Linux 才读取旧版 `vscode/fusion-socks5-port`，等价于 `mixed 端口号`。两者都没有时跟随 SDK。用 `off` 明确停用而不是删除 JSON，以免重新启用旧配置。`vscode setup` 不会重置分流。

`set` 只接受无凭据的 HTTP、HTTPS 或 SOCKS5h 代理地址，不支持额外路径、查询和片段。SOCKS5h 由代理解析目标域名，需指定端口。`mixed` 要求 Agent Host 环境中的 `HTTPS_PROXY`（未设置时读 `https_proxy`）指向同时接受 HTTP 和 SOCKS5 的端口，例如 `http://主机:7890`。可指定端口核对，不必写死 WSL 网关。终端环境不一定与宿主相同；只改编排出口无需重启，但更改宿主环境变量或升级可执行文件后需重新启动宿主。

以 Mihomo 为例，在通用规则之前添加 `AND,((IN-TYPE,SOCKS5),(DOMAIN-SUFFIX,githubcopilot.com),(NETWORK,TCP),(DST-PORT,443)),出口名称`，替换为现有节点或策略组并重载。该规则看不到 HTTPS 路径，也会匹配其他应用通过 SOCKS5 访问同一域名的连接。Hydra 不修改系统代理或第三方规则。

默认只分流编排。`--include-catalog` 额外覆盖 Copilot HTTPS 域名下无正文的 `GET /meta` 和 `GET /models`，不覆盖 GitHub 登录、其他 API 或推理。模型目录由 Runtime 共享，可能在创建会话之前已读取；切换该选项或目录出口后重启 Agent Host 刷新，包括普通 Copilot 会话的可选型号。

JSON 无法解析时不能确认范围，目录和编排请求均会报错。端口不匹配、环境缺失或专用连接失败时，受分流的请求不会使用上次缓存的其他配置或自动重试直连。可用 `vscode fusion-proxy off` 恢复 SDK 默认。若先提示「路由失败，继续使用 Claude」再报「不允许使用非 GPT 模型」，后者是本机拦截非 GPT 回退，不代表 Claude 已执行；还需排查前一次路由失败的原因。

## 原生 Copilot

本机 VS Code 1.151.1 提供隐藏的实验设置 `chat.agentHost.copilot.runtimePath`，需要编辑用户 JSON。使用 [首次配置](../README.md#快速开始) 生成设置。此入口替换的是 SDK 启动的可执行文件，不是整个 VS Code Agent Host；不支持此设置的版本可以使用下面的独立入口。组织策略、登录要求、模型可见性、工具和权限以原生宿主为准。

| 现象 | 检查方法 |
| --- | --- |
| 模型不知道自己的型号或执行身份配置无效 | 在运行 Agent Host 的系统中执行 `vscode identity show` 核对路径。缺少文件默认关闭；JSON 损坏会在发送订阅推理前报错，可用 `vscode identity full` 重写配置或以 `off` 关闭。[三种模式](../README.md#执行身份可选)只影响原生 GPT，模型的自述不能代替执行回执。 |
| 浏览器显示 `invalid_authorize_request`，参数为 `ext_agent_host_id` | 关闭旧授权页，若终端仍在等待请按 `Ctrl+C`，用新版程序重新运行 `vscode setup`。程序会按 [OpenAI 主机标识规范](https://developers.openai.com/siwc/token-sharing-open-source#a-client-vs-an-agent-host) 自动替换旧版无效值，同一数据目录的后续登录复用同一标识。无需删除账号文件。 |
| 没有预期的 GPT | 在本机 Agents 的 **Copilot** 栏查找原生型号。核对当前配置文件的 `runtimePath`、原生账号目录和策略、`vscode setup` 输出的订阅型号。没有对应原生型号时不会临时创建 BYOK 选项。 |
| 看不到 Standard / Fast | 使用新版 `vscode setup` 刷新订阅目录，重启后展开具体 GPT 或 **HydraFusion · GPT**，不是原版 Fusion。旧快照、禁用型号、无 Fast 能力的订阅不会提供速度变体。需支持同厂商 `-fast` 配对的原生选择器。 |
| 选择了 Fast 却提示实际为 Standard | 菜单记录偏好，不能强制服务端采用优先处理。以 Responses 完成事件为准。未确认时不会把速度提升作为成功条件，也不会为此重发。可主动选回 Standard。 |
| 看不到 Fusion High / Max | 档位来自 Copilot 账号和会话策略。默认构建支持已开放的档位，不会解锁或伪造菜单项。普通 Auto / Standard 不等于 High。 |
| HydraFusion · GPT 不能粘贴截图 | 升级后完全退出并重启 VS Code。Standard / Fast 共用图片能力；只有可选 GPT 在 Copilot 和订阅目录中均声明支持图片时才开启。若目录不一致，可直接选择支持图片的 GPT。 |
| `502`、`504` 或流中断 | 连接失败或响应不完整通常返回 502，超时返回 504；已经开始输出的请求通过流内错误报告。先检查已有改动和网络状态。Hydra 不重发可能已计费的请求；若原生 Cascade 交由方案中的模型完成修复，会另行提示。 |
| 审查中发送「引导」后提示重复路由 | 完全退出并重新启动 VS Code，确认已加载 V0.0.2 或更新版本。上一轮完成后，新路由不再需要等待会话空闲。同轮重复请求仍会阻止。 |
| Fusion 提示「路由失败，继续使用 GPT」 | 原生入口不会仅因顶层备用是 Claude 而拒绝方案。若原始方案越界，尚未推理且 Runtime 指定了双方允许的 GPT，本轮可用该模型回答。看到「未执行 Fusion 审查」表示本轮没有经过多模型复核。若回退也被拒绝，检查 `vscode setup` 的订阅目录和 `--pool`，可手动改选可用 GPT。 |
| 仍看到 `Hydra-chatgpt` 或没有上下文菜单 | 确认已重载新版 Runtime，重新选择 Copilot 栏的型号。上下文切换需要原生目录和订阅都提供不同的上下文档位。 |
| 同一个 GPT 出现两次 | 删除旧版手动添加的 HydraFusionCopilot 模型组及其密钥。其他自行配置的第三方组独立管理。 |
| `400 Hydra 本地工具校验失败` | 本次请求还没发到 ChatGPT。下标从 0 开始，按移除可展开的搜索标记后的工具列表计算。比如 `tools[0].tools[1].type=web_search` 指第一个工具组的第二项。只有提示 `type=tool_search` 时才需尝试关闭 VS Code 的 **Search Tools（工具搜索）**，再新建 Copilot 会话。 |
| 关闭工具搜索后仍提示 `tool_search_call` 或 `tool_search_output` | 这些记录来自旧会话历史，不表示开关仍然打开。请新建 Copilot 会话，不要恢复旧会话。 |
| GPT 请求失败 | 用 `status` 检查本应用的 ChatGPT 授权，必要时重跑 `vscode setup` 并重启。订阅不提供的 GPT、缺少完整历史、非 Responses 协议或不支持的档位均会停止，不切换到 GitHub。 |
| 模型回调注册失败 | 检查 Runtime 版本和 Agent Host 日志。若启用了同样占用 SDK 推理回调的本地模型功能，需先停用冲突项。注册失败时不会启动未分流的会话。 |
| SDK 启动异常或希望停用 | 清除 `runtimePath` 恢复内置 Runtime，重启 VS Code。重新配置前先退出其他正在使用这份设置的 VS Code 实例。 |

## 独立入口和前提

| 使用场景 | 支持范围 | 前提或限制 |
| --- | --- | --- |
| 终端对话 | 交互、单次 `-p`、切换模型和订阅、恢复本地会话 | 当前目录作为工作目录，非交互模式不会自动同意写文件 |
| VS Code Agents 窗口 | WebSocket Agent Host、原生会话菜单、工具、权限、用量、取消和重新连接 | 需要支持 Agent Host 的版本。普通扩展侧的模型设置与此入口分开 |
| ChatGPT 套餐 | 通过 Sign in with ChatGPT 调用订阅模型，使用官方 Copilot Agent | 同时需要可用的 GitHub 登录。可选模型取套餐目录与 Runtime 允许目录的交集 |
| GitHub Copilot | SDK 原生会话，使用 GitHub 登录和模型权限 | 本版核对了真实模型目录。跨订阅测试使用模拟的 GitHub 推理，未消耗 GitHub 推理额度验证 |
| 原版命令 | `--provider copilot` 放在第一项，后续参数原样传递 | 整个调用由原版 CLI 处理。可用 `HYDRA_FUSION_COPILOT_NATIVE` 指向其绝对路径 |
| 文件和终端 | 使用 Copilot 内置工具与授权回调，支持执行前确认 | “允许全部”只作用于当前宿主会话。受保护路径、组织策略和强制审批仍然生效 |
| 编辑和流式进度 | 展示公开摘要、补丁生成大小、执行时间、最近一次调用的用量 | 上游可以不返回摘要，也可能返回英文。生成参数不代表已经写文件 |
| 窗口和压缩 | 按会话选择上下文，原生自动压缩和 `/compact` | 可选窗口和思考强度取决于当前模型。压缩可能产生模型用量 |
| 图片 | 独立入口每轮最多 4 张 PNG、JPEG、GIF、WebP，每张不超过 10 MiB | Host 帧和消息上限按 4 张图片的 Base64 长度另加 1 MiB 计算。需要双方目录都声明支持图片，未用付费视觉任务评估回答质量 |
| 自定义工具 | 可显式传入本地 MCP、技能目录和自定义代理。MCP JSON 支持文件开头的单个 UTF-8 BOM | 只加载可信来源。找不到所选代理时不会自动改用默认代理。用隔离的本地样例核对，未覆盖全部第三方工具或并行编排 |
| Fusion | 原版 CLI 入口按原版计费；独立订阅预览需 `fusion-preview` | 不影响上面的默认 VS Code 原生集成。两类入口的改档和接续行为不同，详见[验证记录](FUSION-PROBE.md) |

## 已知限制

| 情况 | 影响和处理 |
| --- | --- |
| WebSocket 上传在写入时超时 | 部分写入错误在上游丢失了错误类型，可能显示为通用连接错误而不是 504。先检查已执行的操作及用量，再决定是否继续。 |
| 重启后恢复独立会话被 Runtime 拒绝 | 某些拒绝无法区分临时错误与权限问题。只能从可见问答恢复时，原生工具结果可能不再可用。先核对文件，必要时让模型重新读取。 |
| Fusion 返回多个审查者 | Runtime 1.0.129 在本地回放中拒绝了含两名 Critic 的四步测试方案。尚未确认线上会下发该方案。这不影响已验证的单模型、Cascade 和单 Critic 流程。 |
| 独立终端在等待输入时取消 | 旧的阻塞读取可能接收下一行。取消问答后若要继续输入，建议退出并重新打开终端程序，避免下一条命令被吞掉。 |

## 验证连续修改

在一个空目录开启新会话，选择 ChatGPT 和支持工具的模型，发送下面的短任务。每轮模型调用都可能使用套餐或积分。

> 请分两次使用 apply_patch。先创建 sample.txt，只写一行 BLUE。等工具返回成功后，第二次把 BLUE 改成 GREEN。确认第二次成功后只回复 OK。

应看到两个独立的写入步骤，最终文件只有 `GREEN`。默认权限可能需要分别批准。在项目源码中，`live_patch_sequence` 检查两次真实的工具调用和回复，`websocket_models_permissions_reconnect_and_cancel` 则在本地重放两次约 32 KB 的修改、权限确认和空结束列表，避免每次改动都使用套餐。

## 出现异常时

| 现象 | 检查方法 |
| --- | --- |
| 连接中断、没有收到 `response.completed` | 查看协议、阶段、耗时及距上次事件的间隔。WSS 会区分 Close 帧及状态码、缺少关闭握手、TCP 重置、非预期二进制帧和空闲超时等。错误类型本身不能证明是哪一段网络断开。先核对已完成的文件操作；如果提示会话已保留，可发送“继续”。这条新消息会产生新的模型请求 |
| 上下文圆圈与累计用量不同 | 圆圈显示当前会话占用，`/context` 查看 Copilot 统计和自动压缩阈值。`/usage` 累计包含多次调用重复读取的历史、后台请求和未完成响应明确上报的用量；单笔未完成请求也显示本轮明细，不增加完成次数 |
| 已命中缓存但看起来还在传数据 | `/usage` 中的 `WSS 增量` 表示只发送新增输入条目。工具声明和请求设置仍会发送。服务端单独报告缓存读取量，输入条目数和计费令牌数不可直接换算 |
| `empty_turn` 或回答提前停止 | 先查看文件或 `git diff`。完整响应中省略的结束列表会用同一响应内已完成的条目补齐。只有参数片段、流中断或请求失败时不会据此执行工具。确实缺少最终回答时，会提示检查已有修改 |
| 等待时间很长 | 检查公开进度、工具参数大小和权限卡片。结束后用 `/usage` 区分响应头、模型首段、第一段工具参数、工具执行和总耗时。较高思考档位可能在开始生成工具参数前花费较长时间 |
| 看不到令牌速度 | 在支持的 VS Code 版本中开启 `chat.responseStats` 和 `chat.responseStatsTokens`，具体值见 [README](../README.md)。输入、输出和速度需要模型上报用量，未报告时保留空值 |
| 缓存读取为 0 | 用 `/cache` 比较前缀、实际输入和读取量。未完成请求只显示真实上报的用量，不确认前缀。切换模型、工具、系统指令或被压缩的历史都可能改变前缀。服务端决定是否缓存。未报告与数值为零分别显示 |
| `subscription_sharing_usage_limit_exceeded` | 检查 [用量设置](https://chatgpt.com/settings/usage) 的套餐状态、应用上限和应用积分使用授权。恢复后，原生入口完全退出并重启 VS Code；独立终端和 Host 输入 `/reconnect`。之后自行发送任务 |
| 独立入口原模型或档位不可用 | 在原账号和工作目录中使用 `--resume <ID> --model <可用型号>`，或在 Host 已恢复的会话中重新选择模型。不会自动改用其他订阅 |
| 多个任务同时刷新登录状态 | 其他任务最多等待 60 秒，再读取刷新后的授权。若仍超时，请检查是否有未完成的登录；Host 可取消当前 ChatGPT 或 Copilot 登录轮次。取消 Copilot 登录只停止并回收本轮启动的登录进程 |
| `reasoning.effort` 被拒绝 | 选择该模型目录支持的档位或恢复“自动”。客户端不会换档后偷偷重发 |
| 看不到某个订阅模型 | 检查两个官方账号、组织策略以及工具和图片要求。`models` 展示的套餐目录可能大于当前会话可用的集合 |
| Runtime 缺失或版本不匹配 | 在发布包目录运行 `.\install-runtime.ps1` 后执行 `.\HydraFusionCopilot.exe doctor`。项目源码使用 `.\scripts\bootstrap.ps1` |
| 独立 Host 连接失败 | 保持启动宿主的终端打开，核对本次启动的连接地址和端口。端口占用时使用 `vscode --port 0`。地址中包含连接凭据 |

## 数据边界

独立入口切换订阅后，已有可见问答会成为新订阅的输入。工具原始结果、未展示的推理和授权信息不会作为切换记录导入。原生入口由 Copilot 选择发送的历史，可能包含工具结果。如需隔离，请新建会话。应用的本地记录和 Copilot Runtime 的原生记录分别管理。清除应用登录不会删除工作文件或原版客户端的会话历史。

排查时只需提供版本、所选模型、思考级别、上下文、耗时和错误代码。请不要分享登录凭据、回环连接地址、完整请求体、工具参数或会话存储目录。
