# HydraFusionCopilot 兼容范围和排错

本版面向 Windows x64。支持 VS Code 原生 Copilot、独立终端和 WebSocket Host。程序不修改原版 Copilot、Codex、系统 PATH 或 VS Code 用户设置。

## 原生 Copilot

本机 VS Code 1.151.1 提供隐藏的实验设置 `chat.agentHost.copilot.runtimePath`，需要编辑用户 JSON。使用 [首次配置](../README.md#快速开始) 生成设置。此入口替换的是 SDK 启动的可执行文件，不是整个 VS Code Agent Host；不支持此设置的版本可以使用下面的独立入口。组织策略、登录要求、模型可见性、工具和权限以原生宿主为准。

| 现象 | 检查方法 |
| --- | --- |
| 浏览器显示 `invalid_authorize_request`，参数为 `ext_agent_host_id` | 关闭旧授权页，若终端仍在等待请按 `Ctrl+C`，用新版程序重新运行 `vscode setup`。程序会按 [OpenAI 主机标识规范](https://developers.openai.com/siwc/token-sharing-open-source#a-client-vs-an-agent-host) 自动替换旧版无效值，同一数据目录的后续登录复用同一标识。无需删除账号文件。 |
| 没有预期的 GPT | 在本机 Agents 的 **Copilot** 栏查找原生型号。核对当前配置文件的 `runtimePath`、原生账号目录和策略、`vscode setup` 输出的订阅型号。没有对应原生型号时不会临时创建 BYOK 选项。 |
| 看不到 Standard / Fast | 使用新版 `vscode setup` 刷新订阅目录，重启后展开具体 GPT 或 **HydraFusion · GPT**，不是原版 Fusion。旧快照、禁用型号、无 Fast 能力的订阅不会提供速度变体。需支持同厂商 `-fast` 配对的原生选择器。 |
| 选择了 Fast 却提示实际为 Standard | 菜单记录偏好，不能强制服务端采用优先处理。以 Responses 完成事件为准。未确认时不会把速度提升作为成功条件，也不会为此重发。可主动选回 Standard。 |
| 看不到 Fusion High / Max | 档位来自 Copilot 账号和会话策略。默认构建支持已开放的档位，不会解锁或伪造菜单项。普通 Auto / Standard 不等于 High。 |
| HydraFusion · GPT 不能粘贴截图 | 升级后完全退出并重启 VS Code。Standard / Fast 共用图片能力；只有可选 GPT 在 Copilot 和订阅目录中均声明支持图片时才开启。若目录不一致，可直接选择支持图片的 GPT。 |
| `502`、`504` 或流中断 | 连接失败或响应不完整通常返回 502，超时返回 504；已经开始输出的请求通过流内错误报告。先检查已有改动和网络状态。Hydra 不重发可能已计费的请求；若原生 Cascade 交由方案中的模型完成修复，会另行提示。 |
| Fusion 方案超出订阅范围或已阻止回退 | 即使只有可选的修复、备用、追问或升级角色越界也会拒绝。检查 `vscode setup` 的订阅目录和 `--pool`。可主动另选可用档位或直接选 GPT；本地名单不能指定 GitHub 云端分工。 |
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
| 图片 | 本地 PNG、JPEG、GIF、WebP，最多 4 张，每张不超过 10 MB | 需要双方目录都声明支持图片。已验证传输和格式校验，未用付费视觉任务评估回答质量 |
| 自定义工具 | 可显式传入本地 MCP、技能目录和自定义代理 | 只加载可信来源。用隔离的本地样例核对，未覆盖全部第三方工具或并行编排 |
| Fusion | 原版 CLI 入口按原版计费；独立订阅预览需 `fusion-preview` | 不影响上面的默认 VS Code 原生集成。两类入口的改档和接续行为不同，详见[验证记录](FUSION-PROBE.md) |

## 验证连续修改

在一个空目录开启新会话，选择 ChatGPT 和支持工具的模型，发送下面的短任务。每轮模型调用都可能使用套餐或积分。

> 请分两次使用 apply_patch。先创建 sample.txt，只写一行 BLUE。等工具返回成功后，第二次把 BLUE 改成 GREEN。确认第二次成功后只回复 OK。

应看到两个独立的写入步骤，最终文件只有 `GREEN`。默认权限可能需要分别批准。在项目源码中，`live_patch_sequence` 检查两次真实的工具调用和回复，`websocket_models_permissions_reconnect_and_cancel` 则在本地重放两次约 32 KB 的修改、权限确认和空结束列表，避免每次改动都使用套餐。

## 出现异常时

| 现象 | 检查方法 |
| --- | --- |
| 连接中断、没有收到 `response.completed` | 查看提示中的协议、阶段、已用时间和最后一次事件的间隔。模型正在生成的半段工具参数不会据此执行。先核对已完成的文件操作。如果提示会话已保留，可在原会话发送“继续”，由 Copilot 加载已有工具结果。这条新消息会产生新的模型请求 |
| 上下文圆圈与累计用量不同 | 圆圈显示当前会话占用，`/context` 查看 Copilot 统计和自动压缩阈值。`/usage` 累计包含多次调用重复读取的历史和后台请求 |
| 已命中缓存但看起来还在传数据 | `/usage` 中的 `WSS 增量` 表示只发送新增输入条目。工具声明和请求设置仍会发送。服务端单独报告缓存读取量，输入条目数和计费令牌数不可直接换算 |
| `empty_turn` 或回答提前停止 | 先查看文件或 `git diff`。完整响应中省略的结束列表会用同一响应内已完成的条目补齐。只有参数片段、流中断或请求失败时不会据此执行工具。确实缺少最终回答时，会提示检查已有修改 |
| 等待时间很长 | 检查公开进度、工具参数大小和权限卡片。结束后用 `/usage` 区分响应头、模型首段、第一段工具参数、工具执行和总耗时。较高思考档位可能在开始生成工具参数前花费较长时间 |
| 看不到令牌速度 | 在支持的 VS Code 版本中开启 `chat.responseStats` 和 `chat.responseStatsTokens`，具体值见 [README](../README.md)。输入、输出和速度需要模型上报用量，未报告时保留空值 |
| 缓存读取为 0 | 用 `/cache` 比较前缀、实际输入和读取量。切换模型、工具、系统指令或被压缩的历史都可能改变前缀。服务端决定是否缓存。未报告与数值为零分别显示 |
| `subscription_sharing_usage_limit_exceeded` | 检查 [用量设置](https://chatgpt.com/settings/usage) 的套餐状态、应用上限和应用积分使用授权。账户余额不保证每个应用都可以使用。恢复后输入 `/reconnect`，再自行发送任务 |
| `reasoning.effort` 被拒绝 | 选择该模型目录支持的档位或恢复“自动”。客户端不会换档后偷偷重发 |
| 看不到某个订阅模型 | 检查两个官方账号、组织策略以及工具和图片要求。`models` 展示的套餐目录可能大于当前会话可用的集合 |
| Runtime 缺失或版本不匹配 | 在发布包目录运行 `.\install-runtime.ps1` 后执行 `.\HydraFusionCopilot.exe doctor`。项目源码使用 `.\scripts\bootstrap.ps1` |
| 独立 Host 连接失败 | 保持启动宿主的终端打开，核对本次启动的连接地址和端口。端口占用时使用 `vscode --port 0`。地址中包含连接凭据 |

## 数据边界

独立入口切换订阅后，已有可见问答会成为新订阅的输入。工具原始结果、未展示的推理和授权信息不会作为切换记录导入。原生入口由 Copilot 选择发送的历史，可能包含工具结果。如需隔离，请新建会话。应用的本地记录和 Copilot Runtime 的原生记录分别管理。清除应用登录不会删除工作文件或原版客户端的会话历史。

排查时只需提供版本、所选模型、思考级别、上下文、耗时和错误代码。请不要分享登录凭据、回环连接地址、完整请求体、工具参数或会话存储目录。
