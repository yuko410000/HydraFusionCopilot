# 上游版本与升级

## V0.0.2 锁定版本

| 组件 | 版本 | 固定提交或校验 |
| --- | --- | --- |
| [Codex CLI](https://github.com/openai/codex/releases/tag/rust-v0.180.0) | `rust-v0.180.0` | `cc8ab2ea5654c15673ca3095fee461c88429a0c3` |
| [Copilot SDK](https://github.com/microsoft/copilot-sdk/releases/tag/v2.0.16) | `v2.0.16` | `14faabdd6c979854d1302eb4468a48efbfb810c4` |
| [Copilot Runtime](https://github.com/github/copilot-cli/releases/tag/v1.0.129) | `1.0.129` · SDK 协议 4 | 安装脚本核验 npm 压缩包的 SHA-512，程序核验可执行文件的 SHA-256 和运行时握手 |
| [Agent Host Protocol](https://github.com/microsoft/agent-host-protocol) | `ahp 1.1.0` | Cargo.lock |

源码检出位于 `upstream/codex` 和 `upstream/copilot-sdk`。仓库只提交固定版本、补丁及构建脚本。`scripts/bootstrap.ps1` 和 `scripts/bootstrap.sh` 遇到不同的提交或未知的本地改动会停止，保留已有检出。`.cargo/config.toml` 禁止 SDK 构建期间自动下载或嵌入另一个 Runtime。

## 查看更新

在已解压的发布包目录运行下列命令。使用源码构建时可把路径换成 `.\target\release\HydraFusionCopilot.exe`。

```powershell
.\HydraFusionCopilot.exe upstream versions
.\HydraFusionCopilot.exe upstream check
```

第一条离线显示版本。第二条只读取三个官方项目的公开稳定版记录，筛掉草稿和预发布版本，列出变更摘要、发布说明链接、相关文件及建议复测范围。比较结果可能被截断。它不会下载二进制文件、更新仓库、改动本机安装或触发推理。

## 评估每次更新

1. 阅读官方发布说明，在单独的开发分支核对差异。SDK 和 Runtime 要一起检查。优先评估修复订阅协议、工具流、权限和会话可靠性的更新。
2. Codex 重点检查 `codex-api` 的模型目录、Responses 请求、会话头，`codex-client` 的流终止和取消逻辑，以及登录组件的授权、刷新和注销。关注新的工具事件、缓存键、用量字段和已完成响应的输出列表。
3. Copilot SDK 重点检查 `CopilotRequestHandler`、会话创建与恢复、授权回调、压缩、模型能力和协议版本。Runtime 单独核验安装来源、哈希和实际握手。检查 VS Code 的 AHP 模型配置、权限和 `chat/usage` 字段。
4. 确认采用后同步修改两个平台的 `bootstrap`、`install-runtime` 脚本、`src/upstream.rs` 及 Runtime 常量，重做必要的最小补丁，核对 `Cargo.lock` 和第三方声明。不要直接将未审查的上游工作树打进发布包。
5. 先进行离线测试和本机 Runtime 验证。使用真实模型时，需在授权范围内用隔离的临时文件验证工具回传、取消、缓存与用量。GitHub 和 ChatGPT 的额度分别核对。

## 构建与验证

Linux 使用 [README](../README.md#开发) 的原生构建流程。SDK 的 `network-forwarding` 要求系统动态 OpenSSL 3，不要静态打包 OpenSSL。已有依赖可用 `bash scripts/bootstrap.sh --offline --runtime-archive /path/to/copilot-linux-x64-1.0.129.tgz`，只核验源码可用 `--source-only`。Linux Runtime 位于 `.tools/copilot-linux-x64`，与 Windows 分开。`bash scripts/package.sh` 离线构建 `x86_64-unknown-linux-gnu`，生成 `dist/*-linux-x64.tar.gz` 及同名 `.sha256`，不覆盖 Windows 校验清单。发行包不含 Runtime。

在 Linux 上运行 `bash scripts/verify-package.sh /path/to/copilot-linux-x64-1.0.129.tgz`，检查归档清单与校验和、空白配置、错误归档拒绝、重复安装、协议握手和原版 CLI 透传。WSL 还可用 `cargo test --locked --lib wsl_reopens_sealed_records -- --ignored` 验证当前 Windows 用户的 DPAPI 加解密。

Windows：

```powershell
.\scripts\bootstrap.ps1
cargo build --locked --release
cargo fmt --check
cargo clippy --locked --no-deps --all-targets -- -D warnings
cargo test --locked
.\target\release\HydraFusionCopilot.exe doctor
```

有完整检出和本地依赖缓存时可使用 `.\scripts\bootstrap.ps1 -SourceOnly -Offline` 复核源码。Codex 补丁开放未经 Agent 事件转换的 HTTP 和 WebSocket 帧，并在消费者关闭时取消 SSE 读取。代码位置见 `patches/codex-copilot-stream.patch`。`patches/copilot-stream-handler.patch` 让自定义流连接也能挂载官方 SDK 的推理分发器。两个补丁均校验结果文件的 Git 哈希；请在独立源码检出中首次应用。

本版的 Codex 补丁会区分 WebSocket Close 状态码、非文本帧、关闭握手缺失和网络读取错误，不回显对端关闭原因。若已有旧补丁检出，请先保留该目录，在干净的锁定版本上重新应用本版补丁；引导脚本不会覆盖已有修改。

默认测试无需推理额度。`native_copilot_runs_tools_through_the_subscription_bridge` 需要已校验的 Runtime 和已登录的 GitHub 模型目录，在临时工作目录通过 SDK 推理回调模拟工具调用、结果回传、上下文档位切换与会话恢复。升级 VS Code 后还应核对其内置 SDK 的 stdio 启动参数、握手、模型列表、会话切换和提供商同步协议。

已经有 GitHub 登录且允许读取模型目录时，可以在临时 PowerShell 中运行下面的测试。模型输出由本地样本提供，文件操作发生在临时目录。

```powershell
$env:C3_NATIVE_TEST = 'metadata-only'
cargo test --locked --lib native_copilot_runs_tools_through_the_subscription_bridge -- --ignored
cargo test --locked --lib -- --ignored --test-threads=1 authenticated_runtime_offline_inference native_image_history native_compaction switch_and_resume_visible_only websocket_models_permissions_reconnect_and_cancel native_execution_isolation_and_recovery read_permission_only_allows_local_files
```

在已校验的本机 Runtime 上，`cargo test --locked --offline --lib native_budget_replay -- --ignored --nocapture` 使用模拟账号和推理，验证 SDK 收到消息后、首次推理前被拒绝的恢复路径。只有核对本次消息标识、内容及未执行的事件边界后，才撤回被拒消息并保留原生会话；不能确认时不撤回，后续从可见问答恢复。

真实订阅测试另行启用，详见 `src/engine/native_test`。它们可能消耗套餐或积分，默认跳过。分发前，先构建锁定依赖，再运行 `.\scripts\package.ps1`。脚本显式指定本机 Windows x64 目标，从 `target\<目标三元组>\release` 取本次构建的程序。可用 `.\scripts\test-offline.ps1` 在临时工程验证打包路径及离线空白归档拦截。临时文件被占用时最多尝试清理 5 次，清理完成才报告成功，持续占用则返回错误。用 `.\scripts\verify-package.ps1 -RuntimeArchive <已下载的官方压缩包>` 验证 ZIP、全新用户目录、错误安装包拦截、重复安装、协议握手和 CLI 入口。
