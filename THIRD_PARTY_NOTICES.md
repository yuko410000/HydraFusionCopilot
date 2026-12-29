# Third-party notices

HydraFusionCopilot is an independent project. GitHub, Microsoft and OpenAI own their respective products and trademarks. The [MIT license](LICENSE) covers the project's original code.

| Component | Source | License |
| --- | --- | --- |
| Copilot SDK for Rust | [v2.0.16](https://github.com/microsoft/copilot-sdk/tree/v2.0.16/rust) | [MIT](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/LICENSE) |
| Codex OAuth modules, API, client, HTTP transport, protocol and utilities | [rust-v0.180.0](https://github.com/openai/codex/tree/rust-v0.180.0/codex-rs) | [Apache-2.0](https://github.com/openai/codex/blob/rust-v0.180.0/LICENSE) and [NOTICE](https://github.com/openai/codex/blob/rust-v0.180.0/NOTICE) |
| Agent Host Protocol types and reducers | [a501ea4](https://github.com/microsoft/agent-host-protocol/tree/a501ea480fde1adc2675243039cb6195085f4b96) | MIT |
| Copilot Runtime | [v1.0.129](https://github.com/github/copilot-cli/releases/tag/v1.0.129) | Separate download from GitHub's npm packages for [Windows](https://www.npmjs.com/package/@github/copilot-win32-x64/v/1.0.129) or [Linux](https://www.npmjs.com/package/@github/copilot-linux-x64/v/1.0.129), subject to the publisher's terms |

The [Codex patch](https://github.com/yuko410000/HydraFusionCopilot/blob/main/patches/codex-copilot-stream.patch) exposes the original Responses events over HTTP and WebSocket, and stops the SSE reader when its consumer disconnects. The OAuth source modules listed in [src/oauth.rs](https://github.com/yuko410000/HydraFusionCopilot/blob/main/src/oauth.rs) are compiled unchanged from the pinned checkout. The distribution selects the Apache-2.0 license for [eventsource-stream 0.2.3](https://github.com/jpopesculian/eventsource-stream/tree/3d46f1c758f9ee4681e9da0427556d24c53f9c01).

The [Copilot SDK patch](https://github.com/yuko410000/HydraFusionCopilot/blob/main/patches/copilot-stream-handler.patch) exposes the SDK's inference dispatcher to custom stream connections. Both archives include `THIRD_PARTY_LICENSES.txt`. Its inventory is generated from the locked Cargo graph for the build target. The inventory includes build and test components. The package excludes upstream Git checkouts and the Copilot Runtime.

The source tree includes supplemental license texts for packages whose crate archives omit their license files. These come from the Agent Host Protocol revision above, [clipboard-win](https://github.com/DoumanAsh/clipboard-win/tree/f5c82a7986ab40b61fc11969cdc10a243e73c175), [OpenTelemetry Rust](https://github.com/open-telemetry/opentelemetry-rust/tree/285dc925f98403ff426acc70968f104dc820d4f2), [ts-rs](https://github.com/Aleph-Alpha/ts-rs/tree/1dce5297090804082e9639d2b7d851ba815aa359) and the [Rust toolchain](https://github.com/rust-lang/rust/tree/58cf8f9c35b355199727627d07ae34a4e2846d67).
