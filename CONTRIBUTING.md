# 贡献指南

请在 Windows 10/11 上准备 Rust **1.90.0** 的 MSVC 工具链、Visual Studio C++ 构建工具及 Windows SDK。桌面窗口需要 WebView2 Runtime。仓库根目录的 `rust-toolchain.toml` 固定版本，`Cargo.lock` 锁定五个成员共用的依赖解析。

| 成员 | 维护范围 |
| --- | --- |
| `mvp/` | CLI、桌面控制面、后台、Rime、记忆库与编译集成 |
| `poc/capture-win/` | UIA、应用适配及隐私门控 |
| `poc/privacy-gateway/` | 脱敏、假名库、任务队列与模型后端 |
| `poc/hud-win/` | 检索 HUD、焦点恢复与剪贴板回填 |
| `poc/wechat-header-ocr/` | 微信窗口定位、裁剪和 Windows OCR |

在仓库根目录运行：

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release --bin typeriary-gui --bin typeriary
```

修改管道、存储、适配器或 HTTP 接口时，请同步对应的[协议文档](docs/protocols/)。使用合成输入与独立的 `--data-dir` 验证；离线 Mock 可覆盖编译链路。保持成员元数据继承与单一锁文件，优先复用已有依赖，避免引入非必要外部 crate。

## PR 自检

- [ ] 说明行为变化、适用模式、验证命令和结果。
- [ ] 保持密码框、黑名单、高权限窗口及自排除门控；阻断样本未入库、未送翻译或模型。
- [ ] 编译出站经过本机隐私网关。日志、错误、提示词、HTTP 和 MCP 不回显凭据或 `vault.key`；未引入遥测。
- [ ] 工作区检查与测试通过；涉及协议、安装、发布或 Agent 工作流时同步更新相应文档。
- [ ] 若涉及漏洞或真实个人数据，使用[私密披露流程](SECURITY.md)。
