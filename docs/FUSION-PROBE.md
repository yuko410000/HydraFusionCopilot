# 原生 Fusion 与 ChatGPT 订阅验证

**Fusion High 已完成一次真实订阅端到端验证。** GitHub 选定 Sol 起草、Luna 审查。审查拒绝后，原方案要求当前订阅不可用的 Claude 修复。宿主在同一个 Copilot 会话里请求了一次新方案，GitHub 选择 Sol 单独完成，最终文本由 ChatGPT 订阅里的 Sol 生成。GitHub 仍可能指定订阅外的模型。

本地分支 `experiment/fusion-probe` 使用 Copilot SDK 2.0.16、Runtime 1.0.129 和项目的 ChatGPT 订阅适配器。只有使用 `fusion-preview` 构建的 CLI 和 VS Code Agent Host 提供实验入口。默认构建保持原状。

## 一次真实完成记录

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

## 仅在需要修复时报告不可用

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

## Gemini 候选和跨家族审查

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
cargo build --locked --offline --features fusion-preview --bin copilot-codex-cli --example preview
```

如需新开隔离的 VS Code 试用窗口，可在已配置本应用登录的 PowerShell 中运行以下命令。请将第一行换成本机的 `Code.exe` 路径。每次使用新目录，单独保存 VS Code 设置和工作文件。窗口启动时只查询目录，不发起推理。

```powershell
$code = 'C:\Program Files\Microsoft VS Code\Code.exe'
$trial = Join-Path (Get-Location) ('.local\fusion-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path (Split-Path $trial) -Force | Out-Null
& .\target\debug\examples\preview.exe $code $trial
```

在 VS Code Agent Host 的新会话选择 **ChatGPT · Fusion High（实验 · GitHub 路由）**。实际目录按账号启用的档位显示。Max 仍是实验入口，上述三次真实推理验证只覆盖了 High。若使用终端，从模型列表选择 `@fusion-high` 或 `@fusion-max`。普通 ChatGPT 和 GitHub Copilot 模型仍保留各自的处理方式。

- **数据范围**　选择实验档位后，GitHub 收到当前问题、可能的历史问题、上次模型和思考档位。发生重排时还会收到模型不可用通知、可用 GPT 名单和接续要求。不会在路由体里附加工具输出、初稿或审查意见。订阅端会收到原生 Copilot 组织的推理输入，可能包含工具返回的文件内容。权限仍由 Copilot 管理。
- **执行范围**　按两个目录的交集检查实际模型请求。模型和思考强度由原生方案选定。当前支持纯文本问题，Copilot 可执行原生工具。附件、无法确认所属阶段的压缩和子代理请求会被阻止。普通模型仍使用原来的上下文管理。
- **失败处理**　只允许在原生审查拒绝且实际修复模型被确认不可用后接续一次。不会因传输错误、普通回退、取消或再次失败自动重排。工具已执行的更改不随模型失败回滚。失败的初稿不作为成功回答交付。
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

在最后一条命令末尾添加 `--repair-offer astra`、`--repair-offer others` 或 `--repair-offer escalate`，可分别检查两种替代建议和 SDK 升级请求。它们都会阻止后续真实推理。

**真实用量**　独立探针中，`--stages chatgpt` 或 `--stages review-chatgpt` 会消耗 ChatGPT 套餐或积分。前者要求完整方案符合目录，后者只接受原生 High 的指定两阶段，允许方案列出不执行的 Claude 备用项。后者要求 `--tier high --max-calls 2`，每个阶段最多一次，审查不通过时以失败结束。`--one-turn` 是独立的 GitHub 推理测试，可能消耗 Copilot 额度。集成测试中的 `native_fusion_live` 需要独立显式启用，最多提交三次订阅推理。测试上限不适用于日常会话。

## 参考

[SDK 的 Fusion 配置](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/docs/features/session-persistence.md#copilot-fusion-names)描述了如何选择档位。[宿主请求接口](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/copilot_request_handler.rs)提供请求和响应的处理入口。[GitHub 的 Fusion 说明](https://docs.github.com/en/copilot/concepts/models/copilot-fusion)和[企业模型策略](https://docs.github.com/en/copilot/how-tos/administer-copilot/manage-for-enterprise/manage-availability-of-default-models#configuring-models-available-for-copilot-fusion)说明了候选模型的限制。尚未确认官方支持通过个人会话指定第三方订阅模型池及相应计费方式。
