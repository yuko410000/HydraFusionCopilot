# HydraFusionCopilot 更新日志

这里记录影响用户的变化。版本号对应 `Cargo.toml`，Git 标签使用 `V` 前缀，日期按 UTC 记录。

## [0.0.2](https://github.com/yuko410000/HydraFusionCopilot/releases/tag/V0.0.2) — 2026-12-26

[安装与升级](docs/RELEASE-V0.0.2.md) · [完整差异](https://github.com/yuko410000/HydraFusionCopilot/compare/V0.0.1...V0.0.2)

### Linux x64 补发

- 新增面向 GNU/Linux x64 和 WSL2 的原生包，单独提供 SHA-256 校验文件。原 Windows 包不变。
- 补发源码还支持可选的 Fusion 分流和执行身份提示，并允许原生 Fusion 声明未使用的 Claude 备用模型，仍不执行非 GPT 推理。

### 新增

- VS Code 原生 Copilot 入口。运行 `vscode setup` 获取用户设置，无需另开 WebSocket Host。
- 在原生菜单中选择订阅支持的 GPT、思考强度、上下文窗口和 Standard / Fast。账号已开放时可选 Fusion High / Max。
- 独立终端在切换订阅时可以一并指定模型；独立 Host 支持多图输入、客户端成员同步及会话和聊天独立命名。

### 变更与修复

- Fusion 审查可以多次使用工具；修正排队引导、子代理归属、修复交接和切换模型时的上下文压缩。未实际执行多模型审查时明确提示。
- 修正排队切换、取消或重连时可能出现的错误 Fast 偏好、上下文窗口和用量显示。
- 工具执行后遇到可确认的断流或本地预算上限时，尽量保留原生历史，等待手动继续。未完成请求只统计上游明确报告的用量。
- 区分普通限流、共享额度暂停、上下文过长和网络中断。改善 Host 取消、输入确认与重订阅，以及带空格路径的离线安装。

### 性能

- 减少 HTTPS SSE 长行分片的重复解析。终端 `sessions` 和无 ID 的 `usage` 不再同时保留全部会话正文。

### 升级注意

- 使用新的安装目录，重新授权并按需运行 `vscode setup`。独立入口的 Fusion 订阅预览仍需从源码启用 `fusion-preview`。
- [已知限制与排错](docs/COMPATIBILITY.md#已知限制)。

## [0.0.1](https://github.com/yuko410000/HydraFusionCopilot/tree/V0.0.1) — 2026-12-25

首个 Windows x64 试用版本，提供独立终端、WebSocket Host、订阅切换、工具审批、会话恢复和用量统计。保留 Git 标签供查阅源码；安装请使用[最新发布版](https://github.com/yuko410000/HydraFusionCopilot/releases/latest)。
