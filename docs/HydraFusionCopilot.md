# HydraFusionCopilot · 设计与验收

## 使用方式

一个程序提供原生 VS Code Copilot 启动入口、终端对话、单次任务和独立 WebSocket Host。保留原版 `copilot` 命令，独立安装和撤回。

[中文入门](../README.md) · [兼容范围和排错](COMPATIBILITY.md) · [构建基线与更新办法](UPSTREAM.md)

## VS Code 原生入口

`vscode setup` 使用本应用的 ChatGPT 授权读取支持工具的 GPT 目录。模型能力快照和账号绑定由系统用户密钥保护。本地用户设置使用 `chat.agentHost.copilot.runtimePath`，远程 Agent Host 使用[宿主根配置](COMPATIBILITY.md#linux-和-wsl2)的 `runtimePath`，VS Code 仍加载自己的 SDK。

```text
VS Code Copilot SDK ↔ HydraFusionCopilot（stdio）↔ 官方 Copilot Runtime
                        └─ CopilotRequestHandler
                           ├─ Fusion High / Max → GitHub 路由 → 校验原始方案及 Runtime 事件
                           ├─ GPT → Router → Codex 客户端库 → ChatGPT
                           └─ 非 Fusion 其他模型、目录及策略 → SDK → 原有提供商
```

启动器校验锁定的 Runtime，原样传入启动参数，在确认 `connect` 前注册 `llmInference.setProvider`。Rust SDK 处理推理回调，不另建 Agent 或会话。VS Code 仍处理权限、工具和会话事件。`models.list` 和 `session.model.list` 在原生目录中筛选订阅支持的 GPT，保留 Copilot 模型 ID、显示名、提供商和策略，不写入 BYOK 注册表。Claude、Gemini 等非 GPT 选项保持不变。

VS Code 通过原生目录的 `billing.tokenPrices` 或 `billing.token_prices` 生成上下文切换菜单。保留原有价格字段，按订阅窗口设置两个档位的大小。新建和切换时按 SDK 的 `contextTier` 向 Runtime 提供窗口、输入和输出预算。恢复会话时如果宿主没有提供型号或档位，先读 `session.model.getCurrent`，再用 `session.options.update` 恢复 GPT 的预算。历史、压缩时机和工具调用仍由原生 Runtime 管理。

速度使用 VS Code 的[同厂商变体配对](https://github.com/microsoft/vscode/blob/5333c1dd678257d8b3d71cbd683e0923ad2d3d0d/src/vs/workbench/contrib/chat/browser/widget/input/modelPicker/modelPickerVariants.ts#L25)。`-fast` 和 `hydra-gpt-fusion` 只用于界面；桥接层在创建、切换、更新和恢复时还原真实 GPT 或原生 `auto` 与 `fusionTier`，在返回当前选择时映射回界面 ID。按账号与会话隔离的选择快照加密保存，不含提示词。只有原生切换获准才更新，延迟切换等待模型事件。关闭会话释放内存，重连核对实际型号，删除会话清理偏好。

Standard 和 Fast 共用双方均支持的图片和思考档位，交集不包含原默认档位时不指定替代值。移除最近的排队项后按 Runtime 返回的待处理标识核对模型选择，移除普通消息不会取消模型切换。核对失败只重读一次队列，不重复移除；仍不确定的选择不能启用 Fast。直接切换 Fusion 档位时按 Runtime 确认的待生效或当前档位校验下一次路由。

订阅目录的 `service_tiers` 与 `additional_speed_tiers` 决定 Fast 能力。Standard 不产生 `service_tier`，Fast 对符合条件的前台请求写入 `priority`。两个传输都从最终 `response.completed` 读取实际档位。`priority` 和 `fast` 才视为确认，`default` / `standard` 与缺少确认分别提示。提示按本轮阶段汇总为临时 `session.warning`，不改写回答或模型历史。

请求回调还检查 Copilot 自行选择的 GPT，避免后台模型请求绕回 GitHub 推理。仅将校验过的 Responses 正文交给订阅传输，不复制 GitHub 的请求头、地址或凭据。原生入口的主回答、压缩和子代理分别建立独立连接，均优先使用 WSS，请求间不复用响应 ID。未获授权、型号不可用和推理错误不触发跨提供商重试。非 Fusion 的其他模型继续使用原提供商。此入口不开放本机模型端口。

可选的[执行身份](../README.md#执行身份可选)在型号和阶段校验后、计算请求缓存前缀前追加到订阅请求的 `instructions`，不写入 `input`。`execution_identity` 的 `model` 取自订阅目录匹配的型号。完整模式下，Fusion 的 `tier` 取自这轮实际路由的 `fusion_mode`，`role` 取自本次获准的阶段；获准单模型回退标为 `fallback`，子代理标为 `subagent`。不会沿用之前的主模型、队列中的下一档或尚未使用的备用型号。

原生 Fusion 每次路由前，通过同一 Runtime 的 `session.model.list` 获取未经界面裁剪的目录和档位，不修改会话策略。对 `POST /model/fusion` 的原始响应、`session.fusion_resolved` 补充的型号和实际调用分别核对。只有核准的 `capi_plan` 才能执行原生分工。主模型、审查和压缩分别使用缓存键。按会话和路由尝试标识隔离轮次；确认上一轮交付后，新 `attemptId` 可以在 `session.idle` 之前启动下一轮。

原生入口允许顶层 `fallback_model_id` / `fallbackModel` 等备用字段声明未使用的 Claude，不改写响应，也不将它加入允许集合。嵌套的修复、升级、追问及实际回退仍须核准。

Windows 和 Linux 都可以[单独分流](COMPATIBILITY.md#fusion-分流)原生路由请求。在向 Copilot HTTPS 目标发送 `POST /model/fusion` 或无正文的 `GET /meta`、`GET /models` 前读取配置。默认跟随 SDK，已配置的专用出口仅在 `include_catalog: true` 时也用于共享模型目录。直连、指定代理或复用混合端口时单独建立客户端，配置相同的目录与编排请求复用连接池，禁止重定向和换出口重试。不改变其他 SDK 请求及订阅传输。

原生 Fusion 按 `subagent.started` 的任务和代理标识绑定子代理，在推理时核对父代理、模型和订阅交集。每个子代理单独使用缓存键，结束或失败后撤销该任务的准入。子代理事件不结束主轮；收到完整响应的子调用计入所属阶段和总请求数，不能替代主阶段交付。

原始方案越界且尚未推理时，拒绝整份方案。只有 `session.fusion_route_failed` 与本次本地拒绝对应，且 `fallbackModel` 是当前会话与订阅共有的 GPT，才允许该模型在主会话单独执行。Runtime 1.0.129 对此路径只发送 `assistant.fusion_phase_completed`，因此核对阶段、模型、状态和请求数后单独提示，不把它算作经过 Fusion 审查。其他路由错误不启用此路径，也不使用独立预览的改档或接续流程。

## 独立终端与 WebSocket Host

```text
终端 / VS Code Agents
        ↓
当前会话的订阅、模型、思考强度、窗口
        ↓
Copilot SDK → Copilot Runtime
        ├─ GitHub Copilot 会话 → 官方模型服务
        └─ ChatGPT 会话 → CopilotRequestHandler
                          ↓
                  订阅参数和工具格式转换
                          ↓
                  Codex 客户端库 → ChatGPT 套餐
                          ↓
              流事件和已完成条目 → Copilot Runtime
        ↓
Copilot 申请权限、执行工具、回传结果、管理历史和压缩
        ↓
终端 / VS Code 原生事件与用量
```

- **会话层**使用官方 Rust SDK 的 `ClientMode::CodingAgent` 和原生会话。两个订阅分别复用自己的 Runtime 进程。工具发现、执行循环、权限请求、重建历史、上下文计算及压缩均由 Copilot 处理。
- **订阅层**通过已登录的 SDK 检查 GitHub 目录和模型策略。ChatGPT 会话只接管受支持的模型请求，使用本应用获得的 ChatGPT 授权。没有本地 HTTP 模型代理、BYOK 配置或第二套自主执行器。
- **宿主层**把终端或 VS Code 的选择、输入和明确的权限决策交给会话。独立 Agent Host 只绑定本机回环地址。VS Code 使用原生模型菜单、权限控件、进度和响应统计。

## 订阅协议

项目采用 OpenAI 面向本地开源应用的 [Sign in with ChatGPT 推理流程](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference)。模型目录和推理使用官方指定的公共资源。计费来自应用获准使用的套餐或积分。程序不会读取 Codex 的登录文件、转发 GitHub 凭据或者修改客户端身份。

[上游限制](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)决定了请求形态。HTTP 下发送完整所需历史，设置 `stream: true`、`store: false`。工具由 Copilot 提供和执行，按订阅协议分组。移除不支持的缓存标记和配置项目，保留业务字段、用户内容、调用标识及工具结果。不会把 Copilot 的 URL、鉴权头或模型专用参数整体透传给另一家服务。

底层链接固定版本的 Codex Rust 库。`ModelsClient` 获取目录，`ResponsesWebsocketClient` 建立加密连接并处理帧，`ResponsesClient` 和 `codex-client` 负责 HTTPS 和 SSE。用[小型补丁](https://github.com/yuko410000/HydraFusionCopilot/blob/V0.0.2/patches/codex-copilot-stream.patch)保留原始 Responses 帧，交给 Copilot Runtime 消费。

HTTPS 收到被分成多段的 SSE 长行时，宿主在交给 Codex 前最多暂存 128 KiB 的无换行片段，减少对未完成行的重复扫描。含行尾的分片立即交给官方解析器，不等下一包或定时刷新。此处理不涉及 WebSocket。

Copilot 与宿主在本机通过 SDK 的请求回调交换完整上下文。宿主面向 ChatGPT 的主模型请求优先使用 WSS。同一条用户消息触发的工具往返复用连接，按 [Codex 增量判断](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/client.rs#L1983-L2049) 检查请求属性、旧输入前缀、上一响应的输出。匹配时引用当前连接上的 `previous_response_id`，只在 `input` 中发送新条目。工具标识、名字或参数发生变化时不能复用。授权、会话和连接间不转移响应标识。

历史或工具定义变化后，在新连接上发送所需的完整上下文，让后续工具结果继续使用增量。回放进度说明时，空的令牌元数据可省略，正文、阶段和非空标注必须相同。只有在推理尚未发出、WebSocket 握手不可用时，主模型才回退到 HTTPS。鉴权、额度和网络策略拒绝会直接返回。压缩和子代理使用独立的 HTTPS 请求。增量传输减少重复上传，缓存命中率和输入量以服务端报告为准。

连接断开、取消或出错后丢弃未完成的网络请求，不切换协议重试。上传或接收期间已收到明确的普通限流（包括 `response.failed` 中的 `rate_limit_exceeded` 和 `slow_down`），即使随后收到关闭帧也按 429 报告。明确的 `429 usage_limit_reached` 不触发共享额度暂停。`response.failed` 的 `context_length_exceeded` 和 `insufficient_quota` 分别提示检查上下文和订阅额度，不根据错误文案推断。

收到流事件后遇到断线，或已确认工具执行、回传分片上传时仅收到服务重启关闭码 1012，保留 Copilot 原生会话标识和本地可见问答，将这一轮标为未完成。工具执行后若下一次响应仅有空的开始事件便收到 ID 冲突的终帧，拒绝终帧并按中断处理。显式继续时，若首个请求连续遇到这种孤立冲突，或只收到一个带 ID 的空开始事件便再次断线，仅在同一原生会话延续已核对的工具记录，不接收异 ID 的内容，不沿用旧用量报告。新的网络连接不会引用旧连接的响应标识，首次推理仍需提交所需的完整历史。

## 为什么流结束时要检查工具列表

Codex 在收到 `response.output_item.done` 时就已经取得完整条目。一次成功的订阅响应可能在 `response.completed` 中返回空的 `output`。本版所用 Copilot Runtime 依赖这份结束列表来识别工具。直接转发这种响应时，界面可能已经显示参数进度，执行器却没有收到调用。

本程序只在当前响应的内存中跟踪已完成条目。结束列表为空或缺失时，且响应成功、条目序号与标识一致、所有工具都已完成，才按原顺序补全。仅含响应 ID 或 ID 与 `usage` 的 `response.completed` 需要逐项确认的工具调用，或与开始事件 ID 一致且完整的单条助手终答，才能为流式和非流式客户端补全。已有的非空结束列表保持原样。失败、取消、内容过滤、标识冲突、重复调用标识、缺失完成事件均不触发补全。终帧带有非空 `error`、`incomplete_details` 或与 `response.created` 明确冲突的响应 ID 时不视为成功，也不作为下次增量请求的依据。参数增量只用于进度提示。审批及执行依旧通过 Copilot。

仅含 ID 和 `usage`，或另带 `end_turn: true` 时，逐项确认的助手 `commentary` 可以位于唯一的 `final_answer` 之前，只有最后的终答算作交付。另带空 `output` 时仍仅补全起始 ID 匹配的单条明确终答。带 `input_transformations` 数组的精简工具终帧保留原诊断，不据此认领工具或跳过增量前缀检查。仅另带 `usage_metadata.amount` 字符串的终帧保留原值；终答或工具仍须逐项核实，不据此推算费用。

请求完成不等于本轮已经交付。按条目标识或输出索引识别的 `commentary`、`partial_answer` 以及 `response.end_turn: false` 不算终答，已完成请求仍按上游报告记录用量。若 SDK 已停止本轮且缺少最终文字，标记未完成，保留原生会话及已执行的工具历史，供用户检查后继续。不会自动重发补丁。

## 会话和用量

1. 每个会话独立记录订阅、账号标识、工作目录、模型、档位、窗口和原生会话标识。相同订阅和模型切换窗口时恢复对应的原生会话。选择其他订阅或模型后把可见问答导入新会话。工作目录、账号和所属原生会话会在恢复前校验。
   终端 `sessions` 和未指定 ID 的 `usage` 仍逐个读取本地记录，分别只保留待显示的摘要或最新匹配记录。按更新时间排序，同秒时再比较文件修改时间。没有额外的明文索引；指定 ID 的 `usage` 直接读取该会话。
2. 上下文窗口来自目录。输入预算扣除输出预留，预留取窗口四分之一、16,384 和模型输出限制中的最小值。272K、872K 在预留 16,384 时分别对应 255,616 和 855,616 的输入预算。实际预算与压缩状态以 SDK 上报为准。
3. 使用账号、会话与分支生成稳定的缓存键。工具回传沿用主会话缓存键，子代理和压缩分支各自隔离。前缀比较只保留摘要值。命中率用上游报告的缓存读取量除以实际输入量。
4. 接收流时分别记录本地准备、响应头、首个可见摘要、首个工具参数、正文首字与总耗时。没有参数增量时，首个工具参数时间取已核对完成条目中非空参数的到达时间，包括仅在完整终帧中收到工具的情况。令牌速度取已结算调用的输出量与时长。事件流的字节速率单独显示。审批与工具执行可能重叠。
5. 进度只使用公开摘要和 SDK 工具事件。加密推理条目保留在提供商协议中，不进入界面、诊断输出或跨订阅的可见问答。模型可以不返回摘要。中文偏好不能保证所有标题均为中文。
6. 独立 Host 在任务归还会话时按最终原生会话记录同步当前上下文快照。压缩预检被拒绝时保留上次快照；切换订阅后取消已派发的请求，不把废弃分支的占用和预算写给旧会话，已上报的实际用量仍计入累计。
7. Host 按连接声明的客户端 ID 和房间维护活动成员。建房时同时登记初始成员；同 ID 的连接重叠时，最后一条该房间的订阅退出才移除该成员。重连需要提供字符串频道数组。重订阅前按原序送出已排队的操作回执，快照后不重放旧序号。成员信息不授予工具执行权限。问答以本次提交的答案为先，省略时只使用同一问题已同步提交的答案。换卡重填时会话、聊天及列表同步恢复待答未读状态。
8. VS Code 的上下文指示器使用 Copilot 的 `session.usage_info`。将最后一次数字快照保存在本地会话记录内，宿主重新启动后可恢复。切换模型或窗口时清空旧统计。如果没有快照，按最近一次主模型调用回报。累计消耗写入 `turnTokenTotals`，包括重复历史和后台请求。压缩请求和子代理的用量不能覆盖主会话占用。
9. 独立 Host 分开维护会话和默认聊天的已读位，开始新轮、请求输入或等待工具审批时同步清除实时状态与快照中的读位。恢复历史时按末轮状态显示空闲或错误。取消后先归还房间，再发布取消终态；不会并发执行同一会话的下一轮。
10. Host 从客户端提供的有效 AHP 1.x 版本中选择最高兼容版本。版本格式错误返回参数错误；仅提供 0.9.x 或其他不兼容版本时返回 `-32005`、支持的版本基线并关闭连接。初始化或重连一次最多恢复 256 个不同的有效频道，超限会明确拒绝本次握手，不会悄悄丢弃末尾频道。

## 请求限制和验收

每轮以逻辑调用和输入摘要识别重复提交。默认不限制普通任务的总时长和调用次数。显式设置 `--limit` 时，工具回传或上下文压缩产生的新请求各自计数。遇到额度限制时暂停该订阅，用户可在处理后主动解除暂停。普通推理出错不会切换到其他订阅或执行隐式付费重试。

| 验收内容 | 验证方法 |
| --- | --- |
| 请求格式、输出列表、缓存和异常 | 本地测试覆盖完整、空、缺失、冲突和中断的响应 |
| 权限、会话和压缩 | 官方 Runtime 配合本地模拟回答，检查实际文件、拒绝、取消、恢复、并发与原生上下文统计 |
| 模型切换 | 在隔离会话核对可见历史导入、工具隐私和独立设置。GitHub 端推理使用模拟服务 |
| 订阅工具 | 固定测试文字和临时文件，验证真实 ChatGPT 调用、二次编辑、结果回传、最终文字和用量 |
| VS Code | 官方客户端发现会话，原生 Agent Host 事件解析、连续编辑、权限、重连及取消 |
| 分发 | 固定版本、许可清单、包内文件白名单、哈希校验、解压至空目录以及 SDK 握手 |

## 范围

程序保持独立安装，不修改用户的 PATH 或原版文件。直接透传原版功能时适用 GitHub 的登录与计费规则。`--pool` 只会缩小订阅准入范围，不控制 GitHub 原生 Fusion 的选型。
