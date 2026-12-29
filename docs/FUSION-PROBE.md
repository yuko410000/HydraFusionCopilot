# 原生 Fusion 与 ChatGPT 订阅验证

## VS Code 原生入口：同一份纯 GPT 方案完成交付

2026 年 12 月 26 日，使用默认构建的 `HydraFusionCopilot.exe --server --stdio`、Copilot SDK 2.0.16 和 Runtime 1.0.129，在空临时目录运行相同的 `clamp` 合成重构题。关闭工具、配置发现、自定义指令和跨会话存储。会话目录显示 9 个 GPT，按 ID、厂商和家族未发现 Claude / Anthropic，High、Max 均已开放。两次均收到 `routeSource=capi_plan` 和 `outcome=completed`，没有降级。

| 档位 | 同一份 GitHub 原生方案内实际执行的阶段 | 备用 / 追问 | 推理次数 | 输入 / 输出令牌 |
| --- | --- | --- | ---: | ---: |
| High · Cascade | `gpt-6.2-sol` 起草 → `gpt-6-luna` 审查并拒绝 → `gpt-6.3-astra` 修复交付 | `gpt-6.1-sol` / `gpt-6.2-sol` | 3 | 9,825 / 791 |
| Max · Single | `gpt-6.3-astra` 直接生成 | `gpt-6-sol` / `gpt-6.3-astra` | 1 | 3,898 / 1,282 |

High 的 Astra 是首份方案的条件修复角色，不是备用或宿主重排。两轮实际推理均使用 ChatGPT 订阅。核对了回答含 `clamp`、NaN 和测试内容，未执行回答中的示例。这里验证的是 VS Code 使用的 stdio 入口，不是界面自动化。其他问题可能得到不同分工；目录没有 Claude 不是使用条件，也不能据此推断地区与分工的因果关系。

选择 **Copilot Fusion → High / Max** 时，GitHub 负责路由。Hydra 不设置云端候选名单、不改写角色、不自动换档。所有执行角色和实际推理都必须符合当前会话和订阅的交集。未选档的新 `fusion` 会话优先 High；普通 Auto、显式档位和恢复的会话不被改写。

**备用声明与实际调用**：原生入口允许 GitHub 方案或 Runtime 事件仅在顶层备用字段列出 Claude。例如 Max · Single 的主模型和追问均为 Astra 时，备用 Opus 不阻止 Astra 执行。此例外不授权任何 Claude 调用，不适用于嵌套目标，也不适用于独立 `fusion-preview` 严格模式。下方离线回放的 Max 样例使用模拟 Claude 备用，核对只有一次 GPT 推理。

**引导与轮次**：用 SDK 在 Judge 开始时发送 `DeliveryMode::Immediate`。Runtime 可以在第一轮完成后、会话空闲前为引导发起新路由。V0.0.2 在已确认交付且 `attemptId` 改变时开始下一轮，同一轮仍只允许一次路由。

**原始方案越界**：如 Max 方案要求 Claude，Hydra 不执行该方案。仅在本次本地拒绝、零推理、路由尝试标识一致时接受 Runtime 的 `fallbackModel`，且它必须是双方都允许的 GPT。核对主会话的单个生成阶段及其请求数后，提示本轮未执行 Fusion 审查。不会因网络错误、无效步骤、未核准的 Runtime 补充目标或已开始的推理而启用该路径。

**审查与修复**：Judge 和 Critic 可以在同一阶段多次调用工具、读取结果并继续推理。轮数由 Runtime 决定；同一审查阶段内输入摘要不变，即使换了调用 ID 也会拦截。每次新推理仍占用请求预算。

**原生子代理**：离线回放让 Max · Single 的 Astra 同轮派发 5 个 `explore`，由 Runtime 选择 Luna。5 个任务均完成，主模型两次调用，最终回执共 7 次。子代理独立去重、隔离缓存，仍受订阅交集和进程预算约束。模拟子代理断流时，主模型可以处理失败并作答，回执只计两次主调用。另一次 Cascade 回放里，子代理成功后起草断流，起草阶段报告 2 次，Repair 交付后总计 3 次。失败的推理不退还本地预算。

Cascade 起草或审查调用失败后，只接受 Runtime 明确指向原方案 Repair 的交接。核对失败阶段、目标阶段、实际模型、修复成功事件、最终来源和用量后，保留原生 `degraded` 回执并向用户提示。失败请求可能没有上游用量，但不会撤销去重或退还本地请求预算。普通回退、无关降级和部分输出不视为修复成功。

本地回放使用已校验的 Runtime、模拟账号、模拟路由和模拟推理，覆盖审查通过、同会话追问后拒绝并修复、审查期间引导、Max 单模型、越界后仅由指定 GPT 回答以及阻止无效方案回退。另从启用工具的长上下文 GPT 会话切换到较小窗口的 Fusion High，核对原生 `model_switch` 压缩成功、起草模型收到摘要且仍能使用工具。摘要单独走 Standard，不计入 Fusion 阶段请求数：

```powershell
cargo test --locked --offline --lib native_fusion_replay -- --ignored --nocapture
```

回放先写入无效的[分流配置](COMPATIBILITY.md#fusion-分流)，核对编排和推理请求均为零，再用 `off` 恢复 SDK 转发，在同一 Runtime 中完成后续场景。这项测试不验证外部代理的实际节点。

回放还在同一宿主切换[执行身份](../README.md#执行身份可选)模式，核对起草、审查、修复、单模型、回退和并行子代理的订阅请求。切回普通 GPT 后只标型号；身份块不进入对话输入或 GitHub 编排正文。

回放还检查中间没有 `session.idle` 的排队场景：保留队列中断 Single 或 Cascade 后由新尝试重新路由，以及 Fusion 完成后按已确认的延迟切换使用普通 GPT 或原生非 GPT 模型。多个切换排队时验证取消后一项不丢失前一项，取消未命中时仍按原顺序执行。普通中断清除尚未执行的 Fast 选择，`flushQueued=true` 保留排队项。

`native_queue_drain_replay` 验证连续两次核销失败时不能越过同型号的早期未知项认领后来的 Fast。遇到首次匹配的普通型号出队事件时只追加一次只读查询，取得新鲜队列 ID 后才恢复匹配，不轮询或重发操作。连续移除消息的复核各自关联原操作，旧重读不覆盖新快照。

`native_resume_order_replay` 分别暂停常驻恢复的型号查询和预算回执，确认同会话切换成功后旧恢复不会覆盖长窗口预算或 Standard 选择。切换被拒时仍补回原预算；其他会话的选择不改变该偏好。

`native_auto_tier_replay` 核对 `switchAutoTier` 取消尚未生效的 Max，以及切回普通 Auto。若回执确认普通 Auto 已替代待切换的 Max，显示当前生效的 High，直到普通 Auto 激活。常驻重连时，待激活的普通 Auto 不覆盖当前 Fusion 速度偏好；激活失败仍保留原档位和速度。根会话确认切到 `balance`、`intelligence`、`efficiency` 或以显式 `autoTier: null` 复位后，才清除原 Fusion Fast。

`native_selection_replay` 对照直接复位、通过 `switchTo(auto)` 复位、待激活时重选 Auto，以及移动普通消息和模型选择。回执中的 `pendingAutoTier: null` 表示默认复位尚未激活，不等于已切换。模型位置以移动成功后查询到的队列 ID 顺序为准，按 Runtime 回执与事件的到达顺序核销，避免旧快照重新启用已出队的 Fast。会话模型目录确认的原生 GPT 在 `getSelectionPolicy` 中也只保留订阅允许的思考档位，原生上下文策略和计费信息保持不变。

`cargo test --locked --offline --lib --features fusion-preview preview_budget_replay -- --ignored --nocapture` 单独验证严格双档位首次推理被拒，以及普通 Fusion 原题未执行、重排绑定前额度耗尽的场景。仅对本轮标识、原题和事件边界均匹配的拒绝执行撤回；Single 的额外失败回执还须对应同一路由、同一模型和零次请求。后续显式发送时复核原生会话及路由历史，不重发被拒原题。

同样的命令改用 `preview_replan_replay` 可验证接续消息已写入后被拒、严格模式换档预检失败和正常换档。原题与接续通知各自有唯一标识和内容摘要；只有相邻的两段失败记录都能核对为未执行，才从原题一次性撤回。

`preview_switch_failure_replay` 验证已确认撤回后换档失败、换档前只读查询期间取消，以及 Single 首选不可用、自动升级后首次推理被本地拒绝。目录 RPC 明确拒绝时，只有核实原档位仍生效、无待切换且没有新派发，才保留原会话。自动升级由 `session.escalate` 产生，不能用普通消息的 `clientTurnId` 代替；必须核对派发消息 ID、升级目标、阶段交接、两段零调用回执和终止错误归属。事件不匹配时不截断历史。

`preview_manual_rejection_replay` 验证成功首答之后的手动复审。只有升级前的 Single 成功回执与原邀约匹配，且父事件链连续、升级的两个阶段均未执行，才从 `session.escalated` 撤回复审尾段，保留原答案和工具结果。另对照首选不可用后自动接续 Solo 的场景：没有 Cascade 交接，必须分别确认原题和升级后的 Single 均为零请求，并核对相邻事件、预留目标、派发和错误归属后才撤回。`preview_review_offer_replay` 验证普通追问、压缩或复审在派发前取消或绑定被暂停时，不消耗原邀约；已派发的邀约不能重复使用。

`preview_interrupted_history_replay` 核对普通重排接续通知在断流后的历史归属，以及 Single 完成工具调用但只返回进度文字或 `partial_answer` 时的显式继续。仅记已核对的接续提示摘要，不交付中间文字。

`preview_switch_failure_replay` 也核对已加载的同一严格模式会话：白名单同步成功、首次派发和换档前，若只读 `model.list` 或 `getCurrent` RPC 明确拒绝，保留已有历史。这不适用于无法确认结果的冷恢复或传输中断。`preview_summary_replay` 在工具回传触发后台压缩后，等主答完成再让摘要成功、断流或明确返回未完成。普通 GPT 已交付的终答可在重开或切换订阅后查看，摘要未报告用量时仍保留错误，不补估令牌。未交付的 Fusion 缓冲文字不写入可见问答，也不随切换订阅导入。

`native_upload_replay` 和 `native_tool_budget_replay` 分别在本地模拟工具结果分片上传遇到 Close 1012、工具后下一次请求被进程预算拦截。重新启动隔离 Runtime 后显式继续，核对原会话 ID、原题和工具结果，不重发旧请求。普通限流明确拒绝与连接中断分开验证。

回放会通过 SDK 附加合成 PNG，检查图片到达起草模型的 `input_image`、图片数据未进入路由请求。Judge 连续两次使用只读 `view`，每次都核对后续输入含对应文件内容；再分别模拟审查和起草断流，核对修复交接及提示。此测试不操作系统剪贴板，也不请求付费视觉推理。

`native_fusion_stdio_live` 另需先构建默认程序、完成 `vscode setup` 并显式授权。`C3_NATIVE_TEST=fusion-stdio-catalog` 只查目录；`fusion-stdio-live` 和 `fusion-stdio-max` 分别会提交真实 High 和 Max 合成题并消耗订阅额度。Cargo 的 `--offline` 不限制运行时联网。

### 目录出口与备用型号对照

2026 年 12 月 29 日，在 Windows 用 Runtime 1.0.129、同一库存迁移合成题和四个空历史会话测试。临时探针让编排请求均经同一香港节点，分别让模型目录沿用 SDK 或使用该节点。实际目录请求都是 `GET /meta`，没有单独的策略请求。四次编排均返回 HTTP 200，拦截了全部模型推理。

| 目录出口 | 账号和会话目录中的 Claude 数 / 总数 | High 备用 | Max 备用 |
| --- | --- | --- | --- |
| SDK 默认 | 9 / 30 | GPT-6.1 Sol | Claude Opus 5.5 |
| 与编排同一香港节点 | 0 / 21 | GPT-6.1 Sol | GPT-6 Sol |

两组原始 High 均为 Sol 起草、Luna 审查、Astra 修复，Max 均为 Astra 单模型。变化出现在目录和 Runtime 补充的备用型号。每档每组仅一次，不能据此保证云端今后永不返回 Claude。该对照不包含 GitHub 网站、Git 操作或 ChatGPT 推理的分流。

### Fast 请求与真实服务档位

2026 年 12 月 26 日，以本应用的 ChatGPT 授权访问公开订阅目录，9 个 GPT 均声明 `service_tiers[].id=priority` 和 `additional_speed_tiers` 中的 `fast`。对 Astra、Sol 分别做一次 HTTPS 和一次 WebSocket 最小合成请求：发送 `service_tier: "priority"` 后，四次 `response.created` 都为 `auto`，`response.completed` 都为 `default`。单独对照 Astra 的 `fast` 字面值，订阅通道返回 HTTP 400；产品按锁定的 Codex 实现发送 `priority`。不能把[公开 API 的 Fast 选项](https://developers.openai.com/api/docs/guides/fast-mode)或模型目录当作本次实际加速的证据。

在默认程序的 stdio 入口验证 Astra Fast → Standard：同会话保留 Low 和 872K，两个合成回答均正确，仅 Fast 轮收到实际为 Standard 的提示。另以 **HydraFusion · GPT → High → Fast** 运行上面的合成题，GitHub 原生 Cascade 由 Sol 起草、Luna 拒绝、Astra 修复，完成 3 次请求，输入 9,794、输出 1,273 个令牌。三阶段均收到 Standard 回执，已分别提示，未重复提交。

`native_fusion_replay` 使用模拟服务检查速度与编排档位互不干扰、仅不支持 Fast 的审查阶段使用 Standard、两类会话断开恢复和历史连续性。`native_speed_stdio` 的 `C3_NATIVE_TEST=speed-stdio-catalog` 仅核对已配置的目录配对；`speed-stdio-live` 会发送两次真实合成题，`native_fusion_stdio_live` 的 `fusion-stdio-fast` 会提交真实路由及订阅推理，均须另行授权。

## 独立 CLI / WebSocket Host 的 `fusion-preview` 实验

以下为独立入口的历史实验与使用说明。接续、换档和 `/escalate` 不是上面 VS Code 原生入口的行为。

### 只接受 GPT 的原生方案

预览提供 **Fusion · 仅 GPT（严格）**，CLI 选择 `@fusion-gpt`。账号开放 High 即可使用，Max 可用时才允许另一档重排。原有 High、Max 入口仍保留，适合允许方案包含未执行的非 GPT 条件修复步骤的场景。三个入口都只会把推理交给当前 ChatGPT 订阅中匹配的 GPT。

1. 在当前 SDK 会话应用 ChatGPT 和 Copilot 模型目录的交集。仓库规则可以继续缩小范围。宿主复核实际生效的模型名单。
2. 新会话先请求原生 High，追问优先沿用 SDK 已确认的档位。核对 GitHub 返回的模型分工，还要检查 Runtime 补充的备用、追问和预设升级目标。即使只在条件修复步骤里出现名单外的型号，也拒绝执行这份方案。
3. 只有确定存在名单外模型且尚未执行任何推理时，才在同一个会话用 SDK 的 `set_fusion_tier` 请求另一个已开放的档位处理原题。档位可能先处于待生效状态，宿主会核对实际发出请求的档位。两份方案都不合规就结束。网络错误、额度错误、用户取消和已开始执行的任务都不会触发换档。
4. 不更改服务端返回的方案。由 Runtime 执行获准的原生工作流，工具、权限和审查仍由 Copilot 管理。标准和实验入口均不会把普通回退算成一次 Fusion 成功。

**限制生效的位置**　这是本机的方案准入条件。GitHub 仍然可能返回名单外的模型，也可能只给出单模型方案。已公开的[企业 Fusion 模型设置](https://docs.github.com/en/copilot/how-tos/administer-copilot/manage-for-enterprise/manage-availability-of-default-models#configuring-models-available-for-copilot-fusion)允许管理员限制云端选池，关闭必要的前沿模型可能使 Max 无法使用。本项目不修改企业或账号设置。

### 多模型与长任务

默认试用入口是 **ChatGPT · Fusion High**。对于有明确完成标准的多步任务，High 可能采用 Cascade。主模型负责工具和工作区，只读 Judge 检查草稿，审查通过即可结束。如实际要求调用订阅之外的模型，宿主会拒绝该调用。严格入口检查所有备用分支，可能拒绝本可由两个 GPT 完成的协作。

[GitHub 的技术说明](https://blog.github.com/ai-and-ml/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/)指出，Fusion 会根据近期对话、切换成本和缓存情况判断是否改变工作流。主对话保留在主模型上，审查者只拿需要的上下文。大多数轮次走 Single。服务端发现某个角色不健康时可能改选一个健康模型，并没有公开的逐角色替换表。

宿主保持原生会话。主模型、审查模型和上下文摘要分别使用独立的缓存键。缓存是否实际命中由上游返回的用量确认，不能由复用缓存键推断。严格模式如需改档，只允许撤回带本次唯一标记、文本一致、无模型或工具执行记录的失败提交。发现其他消息、后台活动或未知事件时保留原记录并停止。真实路由配合模拟模型连续两轮验证中，首问路由两次，追问直接在 Max 路由一次，每轮当前问题只在主模型输入中出现一次。

[SDK 的无限会话](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/types.rs#L1421-L1432)默认在使用量到达 80% 时开始后台压缩，到达 95% 仍未完成才等待。生产构建沿用 Runtime 的设置，实际阈值以会话元数据为准。手动输入 `/compact` 同样由 Copilot 生成摘要。摘要使用 Runtime 选定、当前订阅可用的 GPT，计入订阅用量，与 Fusion 的起草、审查和修复分开统计。若 Runtime 在压缩时保留工具定义但明确设置 `tool_choice: "none"`，宿主在发送摘要前移除这些定义。工具仍可调用、摘要模型不匹配或无法确认所属会话时停止。

用固定示例和模拟模型做了两组独立回归。自动压缩组导入 12 条合成历史，Runtime 报告输入预算 24,000、压缩阈值 19,200。它先生成摘要，再由 Sol 起草和 Luna 审查。手动组在审查通过后输入 `/compact`，没有额外的 GitHub 路由。两组都在原会话追问并确认主模型实际收到摘要。上述回归使用真实 Runtime 和 GitHub 路由，没有消耗真实模型推理来检验摘要质量。

### 仅 GPT 的真实完成记录

2026 年 12 月 26 日，在空临时目录，用下文同一道 `clamp` 题测试。SDK 确认 9 个 GPT 候选。High 的条件修复型号是 Claude Opus 5.5，整份方案在推理前被拦截。在同一个 SDK 会话请求 Max，拿到原生 `capi_plan` 的 Single 方案，使用 GPT-6.3 Astra。两次路由，一次真实订阅推理，零工具调用。未向 GitHub 或 Google 提交模型推理。

| 输入令牌 | 输出令牌 | 其中思考 | 缓存读取 | 正文首字 | 模型耗时 | 测试总耗时 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4,357 | 1,009 | 123 | 0 | 11.19 秒 | 22.81 秒 | 34.05 秒 |

Runtime 确认完成，最终回答 2,005 个字符。程序核对了返回文本包含函数、上下界处理、NaN 和测试，未实际执行生成的示例。上述数字记录于去重修正之前，后续用本地模拟模型验证了去重，未重跑真实请求。此处验证的是一份纯 GPT 单模型方案。

### 仓库备用型号对照

在两个不同的临时 Git 仓库里，使用 [Copilot 的仓库白名单](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference#repository-level-models-allowlist-githuballowed_modelstxt)并单独核对目录，再叠加 SDK 的 `set_allowed_models`。每个会话的初始历史为空，模型推理全部阻断。

| 允许的型号 | 本地策略确认的备用型号 | GitHub High 对同一道重构题的分工 | Runtime |
| --- | --- | --- | --- |
| 9 个 GPT | GPT-6.3 Astra | Sol 起草、Luna 审查、Claude Opus 条件修复 | 拒绝，拦截普通回退 |
| 9 个 GPT 加 4 个 Gemini | Gemini 4 Neon | Sol 起草、Luna 审查、Claude Opus 条件修复 | 拒绝，拦截普通回退 |

两次 HTTP 200 的路由请求体摘要相同，都未带模型策略相关的请求头。单独测 Max 时，仅 GPT 组的重构题、混合组的并发题都返回了可接受的 Astra 单模型方案，Runtime 补充的备用型号是 GPT-6 Sol。由此只能确认这两次方案符合白名单，无法保证下一次的分工。Gemini 在这组实验中只参与候选名单核对，未提交 Google 或 GitHub 模型推理。

复现上述仓库对照时，在原有 `--family-pool gpt` 的路由测试中加 `--repo-fallback gpt-6.3-astra`，或在 `--family-pool gpt-gemini --agy-catalog` 的测试中加 `--repo-fallback gemini-4-neon`。型号必须来自当前目录。测试程序只写自己创建的临时仓库。

## 备用、升级和重排

[原生分工事件](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/generated/session_events/payloads.rs#L3974-L4000)里这几个字段含义不同。

| 字段 | 用途 |
| --- | --- |
| `fallbackModel` | 主模型无法执行时的备用型号。不能据此推断每个步骤都附带一份替代名单 |
| `repairModel` | Cascade 中按需修正初稿的模型 |
| `followUpModel` | 后续追问的推荐型号 |
| `escalation.target` | 可选的更强模型或整份工作流，由 GitHub 预先给定 |

普通 High 和 Max 实验入口会核对 Runtime 的拒绝事件和零调用记录。若首选模型不可用并且 GitHub 给出了可运行的升级方案，会使用原生 [`session.escalate`](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/generated/rpc.rs#L19979-L20005) 派发接续任务。该 RPC 允许传指导文字，没有自选目标型号参数。方案事件、派发回执和实际阶段必须匹配。无可用升级时，允许在原会话请求一次新的原生方案。原生升级后若确实需要订阅外的条件修复，仍可走一次审查拒绝后的重排。重排不能递归。

使用真实 GitHub 路由和模拟模型时，模拟 Luna 仅首次调用不可用，原生 Single 升级成 Sol 起草、Luna 审查的 Cascade。模拟审查通过和拒绝的两条路径均完成了同会话追问。拒绝路径在实际需要 Claude 修复时请求了新的 Sol 方案。另一次将 Luna 完全移出目录，未启用仍需 Luna 审查的升级方案，重排得到 Sol 单模型。也观察过 Max 首选和重排均给出 Opus，整轮失败且没有提交订阅推理。

### 在单模型回答后请求原生多模型复审

在本地预览中，选择 **ChatGPT · Fusion High** 后照常提问。若回答旁出现 `/escalate` 提示，可在同一会话单独发送 `/escalate`。这会使用 ChatGPT 订阅额度。也可以直接追问，不启动复审。用 `/usage` 核对上次实际执行的阶段。

只有 Single 已经成功完成，且 GitHub 为本轮预留了具有不同起草和审查模型的可执行多模型方案时，宿主才显示提示。High 和 Max 允许方案列出条件修复角色，在确实调用它时再检查可用性。严格档仍要核对整个方案。SDK 没有提供预设工作流时，命令本身不会发起路由或推理。

预留方案在本机会话内只用一次。启动复审前核对会话、上一轮标识、问题和回答摘要。改模型、压缩、另发问题或断开会话后不再使用旧方案。调用 SDK 的 `session.escalate` 后，核对派发回执、来源、目标角色和新 Fusion ID。还会在首个复审请求内核对原题及上一条完整回答。宿主不会为启动复审谎报主模型不可用，也不重复提交用户问题。

2026 年 12 月 26 日，个人账号的独立测试在空目录询问 JavaScript `Array.map()` 的返回值。首次路由一次，GitHub 为 Luna 的 Single 回答预留了 Sol 和 Luna 的 Cascade。复审通过预设工作流启动，没有第二次路由。实测用了三次 ChatGPT 订阅推理，均未命中缓存，无工具调用。

| 阶段 | 实际模型 | 输入令牌 | 输出令牌 | 耗时 |
| --- | --- | ---: | ---: | ---: |
| 首次回答 | gpt-6-luna | 3,778 | 33 | 1.99 秒 |
| 复审起草 | gpt-6.2-sol | 3,957 | 50 | 2.39 秒 |
| 独立审查 | gpt-6-luna | 6,213 | 1,572 | 29.71 秒 |

Luna 给出拒绝结论，Runtime 要求 Claude Opus 5.5 修复。本机拒绝 Claude，测试按授权上限结束。**这次复审未完成**，首答仍是已完成的上一轮。使用真实路由和模拟推理的独立测试中，审查通过可直接结束。模拟拒绝时，宿主将审查意见附在接续请求里，由 GitHub 重新选择 Sol 完成回答。两种模拟测试都验证了重复发送命令不会再次执行旧方案，并且可以继续在原会话追问。

### 完整复审与接续验证

在一个全新的临时会话用相同问题验证完整交付。与上面的三次测试分开计数。这次仅在实际收到 Claude 不可用的阶段失败、确认原生重排选出单个可用 GPT、且模型输入中包含原题、初稿、接续通知和对应的审查意见时，才允许第四次推理。

| 阶段 | 实际模型 | 输入令牌 | 输出令牌 | 读取缓存 | 耗时 |
| --- | --- | ---: | ---: | ---: | ---: |
| Single 首答 | gpt-6-luna | 3,773 | 30 | 0 | 1.93 秒 |
| 原生升级，Cascade 起草 | gpt-6.2-sol | 3,949 | 37 | 0 | 2.32 秒 |
| Cascade 审查，拒绝 | gpt-6-luna | 7,462 | 1,056 | 0 | 21.74 秒 |
| 新 Single 交付 | gpt-6.2-sol | 4,349 | 35 | 3,946 | 2.45 秒 |

首答和重排各请求一次 GitHub 路由，升级本身没有新增路由。四次 ChatGPT 订阅推理合计输入 19,533、输出 1,158 个令牌。末次命中 90.7%，全部输入合计命中 20.2%。测试总耗时 46.91 秒，含启动和会话清理。未执行工具，未转发 Claude、GitHub 或 Google 模型推理。服务端确认新方案成功，宿主核对回答已交付、正文包含数组概念、会话连续且只有两条可见问答。末次回答 164 个字符，未对正文另做语义评分。

本次还核对了三个订阅模型都声明支持 `support_verbosity`。原生首答、起草和审查都请求了 `text.verbosity=low`，宿主使用 Codex 的 `TextControls` 保留这一字段。实际思考等级仍取自 Copilot。两次独立测试的审查用时不同，无法据此归因于输出详略设置。

## 普通 High 的真实完成记录

2026 年 12 月 25 日，在空仓库运行合成的 `clamp` 重构题。禁用工具，未发送项目文件。两次路由均收到 GitHub HTTP 200 和原生 `session.fusion_resolved` 的 `routeSource=capi_plan`。第二次使用新的 Fusion ID。所有推理均走 ChatGPT 订阅。

| 原生方案与角色 | 模型 | 输入令牌 | 输出令牌 | 缓存读取 | 耗时 |
| --- | --- | ---: | ---: | ---: | ---: |
| Cascade 起草 | gpt-6.2-sol | 3,660 | 504 | 0 | 12.10 秒 |
| Cascade 审查，结论为拒绝 | gpt-6-luna | 2,125 | 163 | 0 | 6.64 秒 |
| Cascade 修复 | claude-opus-5.5 | 未发送 | 未发送 | — | 在本机拒绝 |
| 新 Single 方案生成最终回答 | gpt-6.2-sol | 4,351 | 595 | 3,657 | 13.93 秒 |

三次推理总输入 10,136，总输出 1,262。最后一次请求的缓存命中率为 84.0%。包含启动和路由的测试总耗时为 44.29 秒。最终回答共 1,683 个字符，包含上下界处理、NaN 和测试内容。测试检查了文本和完成事件，未运行回答里的示例代码。

第一份方案在修复阶段失败。宿主等待 Runtime 确认失败，才通过原生 `send_and_wait` 发送一条接续消息，告知模型不可用、列出当前可选模型、要求复核初稿并完成原题。GitHub 再次选定模型。宿主检查下一次推理的输入包含原题、完整公开初稿和接续消息。接续消息不宣称传递了 Luna 的审查理由。只有原生 `session.fusion_completed` 报告 `outcome=completed`、最终模型和调用数正确、无降级，且收到完整的订阅结果，才交付答案。

此处的成功指**同一用户任务由两份原生方案接续完成**。第一份方案没有完成 Claude 修复。未观察到 GitHub 在收到错误后自行重排，也没有将请求改名后转交给其他模型。单个合成任务不能证明其他任务一定能重排成功。

### 审查意见的交接

后续使用同一道合成题、真实 GitHub 路由和模拟推理做了对比。原版重排时下一位模型能看到初稿，却看不到审查指出的反向边界缺陷。现在仅在原生 Judge 阶段成功完成、明确拒绝初稿并确认修复型号不可用后，宿主将正式审查结果中的 `rationale` 作为 SDK 上下文附件附在接续请求中。它是待核实的审查意见，不能授权工具操作。宿主将接续消息标为代理发起，不把意见拼入路由问题。

发送订阅推理前会检查原题、初稿和接续请求。Runtime 会将上下文附件中的代码字符转义，宿主还原一层 XML 编码后按 JSON 核对本次附件标识、审查模型和正文。缺少已附带的内容就停止。审查结果中没有可解析的意见、正文为空或超过 16 KiB 时，普通预览只要求接续模型重新核对原题和初稿。只有确认带上了意见才在用量中显示“已带审查意见”。宿主的可见历史不添加这份附件，Copilot 可在当前原生会话内保留它。

模拟回归核对了实际推理输入内的审查标记恰好出现一次，重排没有重复执行初稿的工具。交接改动在上面的四次真实推理测试中另行验证，未重跑早期的 `clamp` 付费测试。

## 对照实验，未启用接续时的表现

早期的独立探针使用新建的空历史会话、独立临时 Git 目录和固定的合成代码题。程序核对会话 ID、Fusion ID、阶段 ID 和调用 ID，禁止工具、子代理和模型自动重试。下表列出此前一次真实 High 请求及其后续阶段。

| 步骤 | 结果 |
| --- | --- |
| GitHub 路由 | 一次 `POST /model/fusion`，Runtime 报告 `capi_plan`、`cascade` |
| 起草 | `gpt-6.2-sol`，medium，ChatGPT 订阅，输入 3,531，输出 523，12.1 秒 |
| 交接 | Sol 成功完成后，程序在 Luna 的实际请求中匹配到完整公开初稿，未向日志输出正文 |
| 审查 | `gpt-6-luna`，high，ChatGPT 订阅，输入 2,077，输出 177，6.6 秒。阶段成功，审查结论为 `reject` |
| 条件修复 | Runtime 尝试 `claude-opus-5.5`。请求在本机被拦截，错误消息仅为 `claude-opus-5.5 is unavailable.` |
| 结束 | Runtime 的阶段失败事件含该消息。没有第二次云端路由、备用模型推理或最终回答。已清理临时会话 |

两次订阅请求均走 Codex 客户端库的加密 WebSocket，合计输入 5,608、输出 700 个令牌。两个模型分别首次调用，缓存读取均为零。用量来自模型响应，不能据此推断 GitHub 的计费。实验未将模型推理请求转发给 GitHub。

另一次**模拟**审查通过时，真实 Runtime 采用了本地模拟的 Sol 初稿，报告两次调用、`outcome=completed` 且无降级。此时只有一次路由，未触发 Claude，也没有发送不可用状态。另有真实单模型 Astra 成功记录。单模型成功和模拟通过均不计作真实双模型交付。

## 条件修复模型何时报告不可用

原始实验中，Runtime 收到错误后结束了本轮。后续在两个新的空历史会话中使用真实 GitHub 路由和本地模拟的两阶段回答验证了下面的处理。两次都没有调用真实推理模型。

1. 让 Runtime 按原生方案执行。只列出 Claude 备用项不会发送通知。只有 Sol 完成初稿、Luna 收到初稿并拒绝、Runtime 实际请求 Claude、且对应的修复阶段返回本机拒绝事件后，才允许发送一次状态。
2. 由实验程序在**原 SDK 会话**调用一次 `send_and_wait`，新增内容仅为 `claude-opus-5.5 is unavailable.`。这会创建新的会话消息。SDK 的路由请求还包含原固定题目和上一轮模型、档位。程序校验整份请求，只允许已知字段，禁止发送初稿、审查意见、失败原因或其他历史。
3. 两次 `POST /model/fusion` 后续请求均返回 HTTP 200。新的 Fusion ID 都与各自原任务不同。新方案选择 Sol 单模型，可选升级步骤里仍含 Claude 修复。请求到达路由服务并不意味着路由服务已排除 Claude，也不能确定选中 Sol 是这条状态所致。
4. 这两次探针都在本地拦截了新方案的推理。检查其中一次待发请求时，发现固定题目、模拟初稿标记和不可用状态，未发现模拟审查意见的标记。探针只记录路由成功，未将其记作任务完成。

另外两组对照分别列出 3 个 Astra 或 7 个其他 GPT 作为替代。两次都返回 HTTP 200 和新的 Single 方案，均选择未列在建议名单内的 Sol。未执行后续推理。还有一组调用 [SDK 的 escalate](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/generated/rpc.rs#L19979-L20005)，该 Cascade 会话未接受升级，也没有发起第二次路由。因此，替代清单只能作为建议，实际模型仍须逐次对照订阅目录。

新状态通过主动发起的后续路由送达。未观察到 Runtime 自动向云端报告此错误的专用请求。[SDK 的评分入口](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/generated/rpc.rs#L34859-L34920)针对已发出的用户评分邀请，只有好评和差评，没有设置单模型权重的字段。探针不提交用户评分。

## 为什么不能只靠会话白名单

- 观测到的首次 v2 路由请求体只有 `prompt`、`fusion_mode`、`plan_version` 三个字段。同会话后续请求还可包含 `previous_turn`、`previous_user_messages`。未发现模型列表或相关策略请求头。即使新会话只允许 Sol，路由仍可能返回 Astra。
- 在整份方案被拒绝时，Runtime 有时会重试路由。本地错误信息没有自动加入下一次请求。此前在原生重试时为合成问题附上不可用状态，High 仍给出相同的条件修复模型。已删除这个提前发送状态的选项。
- 程序不会更改云端方案，不会把其他模型的结果标为 Claude 的回答，也不会将普通回退算作 Fusion 成功。

## 企业策略与模型范围

在个人账号的 [Copilot 功能设置](https://github.com/settings/copilot/features) 里，本次检查只找到 Auto 的评估模型开关，未找到按型号关闭 Claude 或修改 Fusion 选池的控件。参见 [个人计划的模型访问说明](https://docs.github.com/en/copilot/how-tos/copilot-on-github/set-up-copilot/configure-access-to-ai-models#setup-for-individual-plans)。没有更改账号设置。

使用 `--route-only --reference --tier high --scenario refactor` 可以在无本机白名单时比较账号目录、会话目录和真实云端分工。探针只输出 Claude 型号与策略状态，不输出服务端条款，缺少状态时显示 `unspecified`。两个独立空历史会话的路由正文摘要相同，GitHub 都选择 Sol 起草、Luna 审查、Claude Opus 5.5 条件修复。第二次还核对到两个目录均报告 9 个已启用的 Claude 型号。没有发送模型推理。这只是此前设置下的基线，无法推断禁用后的行为。

企业所有者在 **AI controls → Copilot → Models → Configure Copilot Fusion models** 可以按模型设定可用状态。仍需满足常规模型策略、用户席位和产品候选表。见 [GitHub 企业模型设置](https://docs.github.com/en/copilot/how-tos/administer-copilot/manage-for-enterprise/manage-availability-of-default-models#configuring-models-available-for-copilot-fusion)。个人 SDK 会话的 `allowedModels` 和仓库的 `fallback` 均不能代替这项云端设置。

[Fusion 档位表](https://docs.github.com/en/copilot/concepts/models/copilot-fusion#copilot-fusion-effort-level-availability-by-copilot-plan)将 High、Max 都列为 Copilot Business 和 Copilot Enterprise 可用。管理员策略可以继续缩小范围。如果只需要管模型，GitHub 有[企业账户单独使用 Copilot Business](https://docs.github.com/en/copilot/concepts/enterprise/about-enterprise-accounts-for-copilot-business)的方案。单开 [GitHub Enterprise Cloud 试用](https://docs.github.com/en/enterprise-cloud%40latest/admin/overview/setting-up-a-trial-of-github-enterprise-cloud#features-not-included-in-the-trial)不包含 Copilot。给持有个人付费 Copilot 套餐的账号分配企业席位会取消其个人套餐，详见[席位分配说明](https://docs.github.com/en/copilot/reference/copilot-billing/seat-assignment)。

验证时使用有权限的隔离测试环境，先记录可见档位，再检查仅保留 GPT 后 High 能否得到不包含 Claude 的完整 Cascade，核对主模型、审查、修复、备用和升级目标。先运行下文的 `--route-only` 探针，确认分工再决定是否验证推理。禁止必需模型时 Max 可能消失。此项目尚未在企业策略下实测，企业设置也不承诺第三方订阅的计费方式。

| 探针结果 | 结论 |
| --- | --- |
| High 返回 Sol 起草、Luna 审查、Astra 条件修复，且其他分支也只含订阅 GPT | 拿到了符合要求的多模型方案，随后仍要验证执行和原生完成事件 |
| High 只给 Single | 当次只证明单模型可路由，不能推断管理员策略永远禁止协作 |
| 回复中仍有 Claude | 先检查所用身份、席位和 Fusion 专用策略，不能以本机会话名单替代云端策略验证 |
| Max 从档位目录消失 | 不再尝试 Max，若 High 仍可用则单独验证 High |

这些是判定条件。已观测的个人订阅结果见上文，尚未观测到表中第一行的企业样例。

## Gemini 候选和跨家族审查

[GitHub 的 Auto 与 Fusion 候选表](https://docs.github.com/en/copilot/reference/ai-models/supported-models#supported-ai-models-for-auto-model-selection-and-copilot-fusion)当前列出 OpenAI、Anthropic 和 Microsoft 的模型。普通 Copilot 目录里能看到 Gemini 不代表它可参加 Fusion。企业策略可以缩小可用范围，不能据此推断可以添加新模型。

在 2026 年 12 月 25 日的对照中，每次都使用新的空会话。第一轮路由只允许固定的题目，每次放行一条原始 GitHub 路由请求。拦截了普通回退和所有后续模型推理。下表的分工来自服务端返回的方案，不能算作执行成功。

| 测试 | 云端分工 | Runtime 的表现 |
| --- | --- | --- |
| High，同一重构题，分别限定 9 个 GPT、9 个 GPT 加 4 个 Gemini、仅 4 个 Gemini | 三次请求体摘要相同。都是 Sol 起草、Luna 审查、Claude Opus 5.5 条件修复 | 全部因当前会话缺少方案所需模型而拒绝。Gemini 单家族组试图普通回退到 Neon |
| 同题 High，再把混合或仅 Gemini 的型号写进题目 | 请求确实带了名单。两次分工均未改变 | 普通回退被拦截 |
| 同题 Max，列出混合名单 | Claude Opus 5.5 生成 | 方案被拒绝 |
| 并发缺陷题，混合名单仅设在 SDK 中 | Max 选 Astra 单模型，High 选前述三阶段 | 只有 Max 方案被接受，主动拦截推理 |
| 库存迁移题，列明两份真实目录的交集 | High 选 Claude Opus 5.5 起草和修订、Luna 审查。Max 选 Claude Sonnet 5.5 生成，可选升级至 Astra | 均被本地策略拒绝 |

[GitHub 对工作流的说明](https://docs.github.com/en/copilot/concepts/models/copilot-fusion#workflow-patterns)写明 Critique 的审查与起草来自不同家族。Cascade 已实测可以由两个 GPT 分别起草和审查。Standard 只用一个模型，当前 Runtime 使用另一条路由路径 `/auto`，探针未放行该路径。这里没有证据表明服务端必须选择 Claude，或允许在提示中指定候选范围。

原版 Google Antigravity CLI 1.6.4 登录后列出 17 个 Gemini 条目。15 个带档位的条目与 GitHub 的 Neon、Carbon、Hydrogen、Helium 四个名称匹配。另两个 Orchestrator 条目没有对应项。仅比较名称，不把 Google 账号或具体档位转给 GitHub。独立的原版 `agy` 审查在 10.4 秒内正确识别了测试函数的错误并给出正确表达式。输入 11,824、输出 182 个令牌，零工具事件。这是 Google 的独立任务，与 Fusion 的模型推理分开。

[Google 使用条款](https://antigravity.google/terms/)允许使用原版工具和子代理，禁止将其用作外部 Agent 的原始推理代理。[Pi 试点](https://support.google.com/accounts/answer/16286513)有单独的套餐和应用要求。程序不仿冒客户端，不复用其他应用的凭据。

若要复现，先把 [Google 原版 Windows x64 1.6.4](https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.4-4620199824064512/windows-x64/cli_windows_x64.exe) 放入 `.tools\agy\1.6.4\agy.exe`。按 Google 官方流程在本机登录。脚本检查固定 SHA-512 并调用 `agy login --status` 和 `agy models`，只输出模型 ID。可用 PowerShell 7 执行以下命令。第二条命令会向 GitHub 发送固定题目和匹配的原生候选名，不会发送项目内容或启动真实推理。

```powershell
cargo build --locked --offline --example fusion_probe
.\examples\agy-catalog.ps1 | .\target\debug\examples\fusion_probe.exe --route-only --tier high --family-pool gpt-gemini --agy-catalog --describe-pool --scenario critique
```

去掉 `--describe-pool` 可只设置 SDK 会话白名单。去掉 `--agy-catalog` 和前面的管道可仅使用 GitHub 原生 Gemini 目录。候选模式必须搭配 `--route-only`，不能启用真实模型调用。

## 本地预览

按 [README](../README.md) 配好项目和应用自身的 ChatGPT 授权。以下命令只构建本地版本。

```powershell
cargo build --locked --offline --features fusion-preview --bin HydraFusionCopilot --example preview
```

如需新开隔离的 VS Code 试用窗口，可在已配置本应用登录的 PowerShell 中运行以下命令。请将第一行换成本机的 `Code.exe` 路径。每次使用新目录，单独保存 VS Code 设置和工作文件。窗口启动时只查询目录，不发起推理。

```powershell
$code = 'C:\Program Files\Microsoft VS Code\Code.exe'
$trial = Join-Path (Get-Location) ('.local\fusion-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path (Split-Path $trial) -Force | Out-Null
& .\target\debug\examples\preview.exe $code $trial
```

VS Code Agent Host 试用默认优先选择 **ChatGPT · Fusion High**。如需排除含非 GPT 备用项的整份方案，选择 **ChatGPT · Fusion · 仅 GPT（严格）**。实际目录按账号启用的档位显示。单独指定档位时可选择 High 或 Max。若使用终端，从模型列表选择 `@fusion-gpt`、`@fusion-high` 或 `@fusion-max`。普通 ChatGPT 和 GitHub Copilot 模型仍保留各自的处理方式。恢复会话时，宿主通过 AHP 的 `ChatState.draft.model` 提供已保存的模型和选项，不写入问题内容。

- **数据范围**　选择实验档位后，GitHub 收到当前问题、可能的历史问题、上次模型和思考档位。发生重排时还会收到模型不可用通知、可用 GPT 名单和接续要求。不会在路由体里附加工具输出、初稿或审查意见。订阅端会收到原生 Copilot 组织的推理输入，可能包含工具返回的文件内容。权限仍由 Copilot 管理。
- **执行范围**　按两个目录的交集检查实际模型请求。模型和思考强度由原生方案选定。当前支持纯文本问题，Copilot 可执行原生工具。支持原生自动压缩和手动 `/compact`。附件、未能验证的压缩和子代理请求会被阻止。普通模型仍使用原来的上下文管理。
- **失败处理**　仅 GPT 最多检验 High 和 Max 两份方案。普通 High、Max 按前述规则处理主模型或条件修复模型不可用的情况。不会因传输错误、普通回退、取消或再次失败自动重排。工具已执行的更改不随模型失败回滚。失败的初稿不作为成功回答交付。
- **核对用量**　同一会话输入 `/usage` 查看最近请求的角色、实际模型、耗时与缓存命中。重排时最终回答前会注明新方案和实际回答模型。跨模型切换只传递可见问答，宿主生成的接续消息和审查文本不加入导出历史。

在真实 GitHub 路由配合本地模拟模型的测试中，原生工具成功读取临时文件，重排后原会话可以继续追问。另一项测试通过本机 WebSocket 交换 AHP 消息，验证只交付一份最终回答、`/usage` 不提交请求、可以切回普通 GPT。这两项没有新增真实订阅推理。

## 运行探针和测试

先按 [README](../README.md) 准备依赖。以下单元测试完全离线，覆盖错误状态、精确初稿交接、会话隔离、重复调用和拒绝后停止。

```powershell
cargo test --locked --offline --features fusion-probe --example fusion_probe
cargo test --locked --offline --features fusion-preview --lib fusion::tests
```

以下命令依赖已有登录。它们会查询目录并让 GitHub 路由固定题目，拦截真实模型推理。第二条模拟审查通过，第三条模拟拒绝并验证修复失败后的状态通知。

```powershell
cargo run --locked --example fusion_probe -- --route-only --tier high --gpt-only --scenario refactor
cargo run --locked --features fusion-probe --example fusion_probe -- --stages review-fixture --tier high --max-calls 2
cargo run --locked --features fusion-probe --example fusion_probe -- --stages review-rejected-fixture --tier high --max-calls 2
```

在最后一条命令末尾添加 `--repair-offer astra`、`--repair-offer others`、`--repair-offer escalate` 或 `--repair-offer review`，可分别检查两种替代建议、SDK 升级请求和要求独立复核的自然语言请求。它们都会阻止后续真实推理。最后一组实测仍是 Single，GitHub 同时预留了可以升级的 Cascade。

已配置登录时，可通过以下命令验证压缩、追问和改档。会发送固定问题给 GitHub 路由，模拟推理不读取真实项目。

```powershell
$env:C3_NATIVE_TEST = 'fusion-fixture'
foreach ($case in @('review','review_fix','review_host')) {
    cargo test --locked --offline --features fusion-preview --lib "engine::native_test::fusion_test::native_fusion_$case" -- --ignored --exact --nocapture
}
cargo test --locked --offline --features fusion-preview --lib native_fusion_automatic -- --ignored --nocapture
cargo test --locked --offline --features fusion-preview --lib native_fusion_compact -- --ignored --nocapture
cargo test --locked --offline --features fusion-preview --lib native_fusion_limited -- --ignored --nocapture
Remove-Item Env:C3_NATIVE_TEST
```

**真实用量**　独立探针中，`--stages chatgpt` 或 `--stages review-chatgpt` 会消耗 ChatGPT 套餐或积分。前者要求完整方案符合目录，后者只接受原生 High 的指定两阶段，允许方案列出不执行的 Claude 备用项。后者要求 `--tier high --max-calls 2`，每个阶段最多一次，审查不通过时以失败结束。`--one-turn` 是独立的 GitHub 推理测试，可能消耗 Copilot 额度。集成测试中的 `native_fusion_live` 需要独立显式启用，最多提交三次订阅推理。`native_fusion_astra_once` 使用独立开关，只允许一次经过核对的 Astra 单模型订阅回答。测试上限不适用于日常会话。

原生升级的真实测试 `native_fusion_review_live` 单独限制在三次或四次订阅请求以内，必须显式选择相应测试方式。四次验证中只有确认第三步的拒绝、条件修复不可用、GitHub 重排和完整审查交接，才允许最后一次单模型推理。

## 参考

[SDK 的 Fusion 配置](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/docs/features/session-persistence.md#copilot-fusion-names)描述了如何选择档位。[宿主请求接口](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/copilot_request_handler.rs)提供请求和响应的处理入口。[GitHub 的 Fusion 说明](https://docs.github.com/en/copilot/concepts/models/copilot-fusion)和[企业模型策略](https://docs.github.com/en/copilot/how-tos/administer-copilot/manage-for-enterprise/manage-availability-of-default-models#configuring-models-available-for-copilot-fusion)说明了候选模型的限制。尚未确认官方支持通过个人会话指定第三方订阅模型池及相应计费方式。
