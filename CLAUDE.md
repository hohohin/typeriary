请先阅读并遵循仓库根目录的 [AGENTS.md](AGENTS.md)，开工前先查 [PROJECT.md](PROJECT.md)。

在工作区根目录运行：

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release --bin typeriary-gui --bin typeriary
```

密码框与黑名单输入必须丢弃。远端编译须先经本机隐私网关；日志、错误、HTTP、MCP 与提示词不得泄露凭据、`vault.key` 或隐私锁口令校验材料。远程实时翻译会发送未提交草稿原文。
