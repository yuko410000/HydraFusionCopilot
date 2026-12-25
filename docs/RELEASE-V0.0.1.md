# Copilot-Codex-Cli V0.0.1 · Windows x64 试用版

在终端或 VS Code 的 Agents 窗口里，让 Copilot 执行工具和管理会话。选择 ChatGPT 模型时，通过 Codex 的客户端库使用已授权的 ChatGPT 套餐或积分。选择 GitHub Copilot 模型时，按 GitHub 的订阅规则运行。

## 开始使用

下载 ZIP 和 `SHA256SUMS.txt`，核对哈希，解压到独立目录。运行以下命令安装固定版本的官方 Runtime 并检查握手。

```powershell
.\install-runtime.ps1
.\copilot-codex-cli.exe doctor
```

进入需要操作的工作目录，用完整路径启动程序。直接启动进入终端会话，加 `vscode` 启动本机 Agent Host。首次使用时根据提示登录。ChatGPT 模式也需要 GitHub 登录和对应模型权限。无需安装自定义 VS Code 扩展，原版 `copilot` 保持可用。

## 本版重点

- 在会话里切换订阅、模型、思考强度和可用上下文窗口。切换会把已有可见问答带给另一家服务，需要隔离时请新建会话。
- 保留 Copilot 的工具执行、权限确认、会话恢复及上下文压缩机制。支持本地 MCP、技能和自定义代理配置。
- 修复连续补丁中已完成的工具调用因结束列表为空而丢失的问题。只有完成状态和标识一致的事件可以补齐。不会自动重发任务。
- 显示公开摘要、工具参数进度、缓存读取、输入输出用量和已结算请求的令牌速度。用 `/usage`、`/cache`、`/context` 查看详情。
- `upstream check` 可手动查看 Codex、Copilot SDK 和 Copilot CLI 的稳定版本及相关变动。

## 限制

本版使用官方 SDK 与单独下载的 Runtime。GitHub 推理链路在测试中使用模拟结果，真实账号只验证了登录和模型目录。ChatGPT 订阅已验证真实工具回传及连续两次修改。摘要语言、服务速度和缓存命中因模型及服务端状态而异。没有接入自定义 Fusion 编排。

[完整说明](https://github.com/yuko410000/Copilot-Codex-Cli/blob/V0.0.1/README.md) · [兼容范围和排错](https://github.com/yuko410000/Copilot-Codex-Cli/blob/V0.0.1/docs/COMPATIBILITY.md)
