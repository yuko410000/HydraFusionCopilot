# 原生 Fusion 与 ChatGPT 订阅验证

**已验证原生双模型交接。未验证双模型完成整轮任务，也没有实现仅用 GPT 的云端候选池。** 本实验使用 Copilot SDK 2.0.16、Runtime 1.0.129 和项目的 ChatGPT 订阅适配器。程序保存在本地分支 `experiment/fusion-probe`。普通 CLI 和 VS Code Agent Host 不启用此路径。

## 实测

每次测试使用新建的空历史会话、独立临时 Git 目录和固定的合成代码题。程序核对会话 ID、Fusion ID、阶段 ID 和调用 ID，禁止工具、子代理和模型自动重试。下表只列出一次真实 High 请求及其后续阶段。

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
4. 新方案的推理在本地拦截。检查其中一次待发请求时，发现固定题目、模拟初稿标记和不可用状态，未发现模拟审查意见的标记。尚未验证实际修复能否完成。不会将新一轮的路由成功记作上一轮修复成功。

新状态通过主动发起的后续路由送达。未观察到 Runtime 自动向云端报告此错误的专用请求。[SDK 的评分入口](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/generated/rpc.rs#L34859-L34920)针对已发出的用户评分邀请，只有好评和差评，没有设置单模型权重的字段。探针不提交用户评分。

## 为什么不能只靠会话白名单

- 观测到的首次 v2 路由请求体只有 `prompt`、`fusion_mode`、`plan_version` 三个字段。同会话后续请求还可包含 `previous_turn`、`previous_user_messages`。未发现模型列表或相关策略请求头。即使新会话只允许 Sol，路由仍可能返回 Astra。
- 在整份方案被拒绝时，Runtime 有时会重试路由。本地错误信息没有自动加入下一次请求。此前在原生重试时为合成问题附上不可用状态，High 仍给出相同的条件修复模型。已删除这个提前发送状态的选项。
- 程序不会更改云端方案，不会把其他模型的结果标为 Claude 的回答，也不会将普通回退算作 Fusion 成功。

## 运行

先按 [README](../README.md) 准备依赖。以下单元测试完全离线，覆盖错误状态、精确初稿交接、会话隔离、重复调用和拒绝后停止。

```powershell
cargo test --locked --offline --features fusion-probe --example fusion_probe
```

以下命令依赖已有登录。它们会查询目录并让 GitHub 路由固定题目，拦截真实模型推理。第二条模拟审查通过，第三条模拟拒绝并验证修复失败后的状态通知。

```powershell
cargo run --locked --example fusion_probe -- --route-only --tier high --gpt-only --scenario refactor
cargo run --locked --features fusion-probe --example fusion_probe -- --stages review-fixture --tier high --max-calls 2
cargo run --locked --features fusion-probe --example fusion_probe -- --stages review-rejected-fixture --tier high --max-calls 2
```

**会消耗 ChatGPT 套餐或积分的实验**必须显式选择 `--stages chatgpt` 或 `--stages review-chatgpt`。前者要求完整方案符合目录，后者只接受原生 High 的指定两阶段，允许方案列出不执行的 Claude 备用项。后者要求 `--tier high --max-calls 2`，每个阶段最多一次，审查不通过时以失败结束。这个数字只限制单次实验，不限制日常任务。`--one-turn` 是独立的 GitHub 推理测试，可能消耗 Copilot 额度。

## 参考

[SDK 的 Fusion 配置](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/docs/features/session-persistence.md#copilot-fusion-names)描述了如何选择档位。[宿主请求接口](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/copilot_request_handler.rs)提供请求和响应的处理入口。[GitHub 的 Fusion 说明](https://docs.github.com/en/copilot/concepts/models/copilot-fusion)和[企业模型策略](https://docs.github.com/en/copilot/how-tos/administer-copilot/manage-for-enterprise/manage-availability-of-default-models#configuring-models-available-for-copilot-fusion)说明了候选模型的限制。尚未确认官方支持通过个人会话指定第三方订阅模型池及相应计费方式。
