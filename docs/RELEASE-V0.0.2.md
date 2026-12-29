# HydraFusionCopilot V0.0.2 · Windows x64 / Linux x64

**现在可以直接在 VS Code 的 Agents → Copilot 中使用 ChatGPT 订阅提供的 GPT。** 不必另开 WebSocket Host，也不必配置 API Key。工具执行、权限审批、会话历史和上下文压缩仍由 Copilot 管理。独立终端与 WebSocket Host 继续可用。

## Linux x64 / WSL2 补发

按 **Agent Host 所在系统**选包。仅在 Windows 版 VS Code 打开 WSL 终端，仍应为 Windows 本地宿主选 Windows 包。Linux 包适用于 GNU/Linux x86-64（在 Ubuntu 22.04 / OpenSSL 3 上构建），发行包不含官方 Copilot Runtime。

1. 下载 `HydraFusionCopilot-V0.0.2-linux-x64.tar.gz` 和 `HydraFusionCopilot-V0.0.2-linux-x64.tar.gz.sha256`，不要选自动生成的 Source code。在下载目录校验，**校验通过后**再解压到新的固定目录：

   ```bash
   sha256sum -c HydraFusionCopilot-V0.0.2-linux-x64.tar.gz.sha256
   ```

2. 在解压目录安装官方 Linux Runtime，检查握手，并按需设置 VS Code 原生入口：

   ```bash
   bash install-runtime.sh
   ./HydraFusionCopilot doctor
   ./HydraFusionCopilot vscode setup
   ```

3. Linux 桌面把输出的 `chat.agentHost.copilot.runtimePath` 合并到 VS Code 用户设置；WSL / SSH 远程 Agent Host 通过 **Open Host Settings** 将输出的 `runtimePath` 合并到宿主设置。重启对应的宿主。Linux 单独授权，不复用 Windows 账号文件。前置条件和离线安装见 [Linux x64 和 WSL2 指南](https://github.com/yuko410000/HydraFusionCopilot/blob/main/README.md#linux-x64-和-wsl2)。

Linux 补发版包含可选的 Fusion 分流和执行身份提示，并允许原生 Fusion 声明未使用的 Claude 备用模型，但不会执行它。原 Windows ZIP、`SHA256SUMS.txt` 和 `V0.0.2` 标签不变；以下原版说明按 Windows 首发版记录。

## Windows x64 安装与升级

1. 下载本页 **Assets** 中的 `HydraFusionCopilot-V0.0.2-windows-x64.zip` 和 `SHA256SUMS.txt`，不要选自动生成的 Source code。用 PowerShell 计算 ZIP 的 SHA-256，与校验文件逐字核对；不一致请勿运行。

   ```powershell
   Get-FileHash .\HydraFusionCopilot-V0.0.2-windows-x64.zip -Algorithm SHA256
   Get-Content .\SHA256SUMS.txt
   ```

2. 解压到一个新的固定目录。在该目录打开 PowerShell，安装单独分发的官方 Copilot Runtime 1.0.129，再检查版本和握手：

   ```powershell
   .\install-runtime.ps1
   .\HydraFusionCopilot.exe doctor
   ```

3. 使用原生入口时运行 `.\HydraFusionCopilot.exe vscode setup`，按提示授权 ChatGPT，把输出的 `chat.agentHost.copilot.runtimePath` 合并到 VS Code **用户设置**，完全退出并重启 VS Code。只使用独立终端时，在工作目录用完整路径启动 EXE 即可。

从 0.0.1 升级时请保留旧目录。默认数据目录已变更，不会自动迁移登录或独立会话。已有新版配置的用户请沿用原来的 `--account`、`--pool` 和 `--limit` 参数。要恢复内置 Runtime，删除上述 VS Code 设置并重启即可。

## 模型与 Fusion

- 通过 `chat.agentHost.copilot.runtimePath` 启动官方 Copilot Runtime。GitHub 负责编排，核准的 GPT 推理使用已授权的 ChatGPT 订阅。
- 原生入口支持账号已开放的 **Fusion High / Max**。在具体 GPT 或 **HydraFusion · GPT** 上选择 **Standard / Fast**。Fast 是请求偏好，不保证加速，未生效或未获确认时会提示，不重复提交。
- 只提供双方目录共同支持的 GPT、思考强度、图片能力和上下文档位。切换、排队、取消及重连时按实际生效的选择恢复速度和窗口。
- 如果 GitHub 返回的原始方案含订阅外模型，且尚未开始推理，允许 Runtime 为本轮指定的订阅内 GPT 单独回答。界面会提示「未执行 Fusion 审查」。不向 Claude 等其他提供商提交该轮推理，也不自动切换档位。

## 修复问题

- **引导被误判为重复路由**：审查期间发送的引导若成为下一轮，上一轮确认完成后即可继续，无需等待会话空闲。同一轮仍防止重复提交。
- **原生 Fusion 子代理被拒**：核对 Runtime 实际派发的任务、父代理与模型，允许订阅内 GPT 并行工作。子代理失败不再被误当成主轮失败，阶段用量按完整响应核对。
- **审查调用工具后中断**：Judge / Critic 可以读取工具结果后继续推理。若起草或审查失败，按原生方案核对 Repair 交接并提示结果。
- **切换模型时压缩失败**：允许 Runtime 携带已明确禁用的工具定义，摘要请求不会使用工具。
- **截图无法粘贴**：双方模型目录均支持图片时，HydraFusion · GPT 的 Standard / Fast 入口会声明视觉能力。
- **网络与额度**：区分普通限流、共享额度暂停、上下文过长、WebSocket 关闭和空闲超时。仅累计实际报告的用量，未完成请求不算作成功，不自动重发可能已计费的请求。
- **会话恢复**：独立入口发送前触及 `--limit` 不再清除原生会话关联。工具已执行后发生可确认的中断时，保留工具历史并提示手动继续。摘要失败不再丢失已展示的主回答。旧型号下架后可用 `/provider <订阅> <模型 ID>` 重新选择。
- **模型与授权**：正确过滤 SDK 明确声明不支持工具的模型；并发刷新授权时有界等待并复用已更新的登录状态。
- **独立 Host**：支持每轮最多 4 张、每张最大 10 MiB 的图片。修正登录取消、重连时的成员状态、权限与问答卡片同步、无效选项重填和多端读写状态。
- **命令和提示**：交互终端 `//compact` 只发送文字。原生入口额度暂停后提示重启 VS Code，不再建议使用独立入口的 `/reconnect`。
- **安装与打包**：修复离线归档路径解析及设置 Cargo 编译目标时可能误打包旧程序的问题。

## 性能

减少 HTTPS SSE 长行的重复解析，并让命令行查询只保留需要的会话数据。

| 同机离线负载 | 本次优化前 | 优化后 |
| --- | ---: | ---: |
| 75 KiB 短答与工具输出混合基准，全进程 CPU 时间 | 11.19 s | 5.81 s |
| 1 MiB SSE 长行，4 KiB 分片，解析耗时 P50 | 133.77 ms | 7.01 ms |
| 128 个会话，无 ID 的 `usage` / `sessions` 进程私有内存采样峰值 | 35.78 / 36.55 MiB | 3.00 / 3.00 MiB |

数据为 Windows x64 Release 构建、相同合成输入交替运行三组的中位数，比较的是本版优化前后，并非与 0.0.1 直接比较。短答耗时基本不变；历史查询仍逐份读盘，本次增加约 10–21 ms。结果不代表线上模型、WebSocket 或官方 Runtime 提速。

## 使用前须知

- 原生入口依赖 VS Code 的实验设置，模型和档位以账号及组织策略为准。默认发行包支持原生 Fusion；独立终端和 Host 的订阅 Fusion 仍为可选源码预览。
- GitHub 会收到 Fusion 编排所需的问题和相关历史。GPT 推理会消耗 ChatGPT 订阅额度；独立入口切换订阅会把可见问答交给新订阅。需要隔离时请新建会话。
- 本轮回归使用官方 Runtime 和模拟账号、路由及推理，不代表线上每次都会返回相同方案。双 Critic 方案、冷恢复被拒、写超时分类和终端取消问答仍有[已知限制](https://github.com/yuko410000/HydraFusionCopilot/blob/V0.0.2/docs/COMPATIBILITY.md#已知限制)。
- 项目原创代码采用 [MIT 许可证](https://github.com/yuko410000/HydraFusionCopilot/blob/V0.0.2/LICENSE)。第三方组件和官方 Runtime 适用各自条款。

[快速开始](https://github.com/yuko410000/HydraFusionCopilot/blob/V0.0.2/README.md#快速开始) · [更新日志](https://github.com/yuko410000/HydraFusionCopilot/blob/V0.0.2/CHANGELOG.md) · [完整差异](https://github.com/yuko410000/HydraFusionCopilot/compare/V0.0.1...V0.0.2)
