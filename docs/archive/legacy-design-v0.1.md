> [!WARNING]
> 这是早期 v0.1 技术方案归档。部分管道名、UI 框架与存储方案已经过时。请以 [当前架构](../../ARCHITECTURE.md) 和 [协议文档](../protocols/) 为准。

# Typeriary 技术开发与落地执行方案（MVP v0.1 — Windows 首发版）

## 1. 项目定位与 MVP 目标

**核心定位**：基于 RIME（小狼毫 / Weasel）输入法生态打造的“被动式工作记忆编译器”。无感捕获日常工作中的上屏文本与窗口上下文，经本地隐私脱敏与假名置换后，由 AI 编译为**客观、防泄密、一眼唤醒记忆**的每日工作简报。

**MVP 核心边界**：
*   **首发平台**：**Windows 10 / 11**（架构保持跨平台解耦，macOS Squirrel 适配顺延至 P5）。
*   **一期必做（MVP v0.1）**：
    *   开箱即用的定制版 Weasel 输入法（内置 `rime-ice` 雾凇拼音词库）。
    *   Rust 后台守护进程 + 主流办公软件（微信、飞书、IDE、浏览器）对话对象/文件嗅探。
    *   本地隐私防火墙（密码框熔断 + 正则脱敏 + 本地 `[P1]` 假名双向置换）。
    *   两阶段 AI 编译链路：输出“电报体”日报、三档颗粒度滑块与隐形待办承诺提取。
    *   极简桌面端 UI（托盘常驻、时间轴复盘、隐私黑名单）。
*   **暂不做（留作 v0.2+）**：全局光标 `/diary` 唤起、跨月 RAG 知识图谱、未发送草稿情绪分析、社区插件市场。

---

## 2. 总体技术架构：Weasel 瘦采集端 + Rust 守护进程分离

> **核心工程原则**：**严禁在输入法前端（TSF DLL）或 `WeaselServer.exe` 内部执行网络请求、数据库写入或 UIA 树遍历。**
> 输入法处于系统高敏感链路，任何阻塞都会导致全局打字卡顿或宿主软件崩溃。必须采用**“瘦采集端 + 胖守护进程”**的异步 IPC 分离架构。

```text
┌────────────────────────────────────────────────────────────────────┐
│  [Layer 1: 采集层 - 定制版 Weasel（小狼毫）] (C++)                  │
│  • 预打包 librime + 雾凇拼音 (rime-ice) 现代词库                    │
│  • 埋点位置：仅在 WeaselServer.exe 的 Commit 回调中采集（不动 DLL） │
│  • 采集内容：最终上屏文本 + 退格次数 / 输入耗时（击键韵律）          │
│  • 非阻塞异步推送 (Fire-and-Forget)，超时 5ms 直接丢弃，零卡顿      │
└───────────────────────────────┬────────────────────────────────────┘
                                │ Windows Named Pipe (\\.\pipe\typeriary_ipc)
                                ▼
┌────────────────────────────────────────────────────────────────────┐
│  [Layer 2: 核心守护进程 - Typeriary Daemon] (Rust)                  │
│  1. Context Engine : Win32 活跃窗口 + UI Automation (UIA) 嗅探对象 │
│  2. Privacy Shield : UIA IsPassword 熔断 / 正则脱敏 / 假名置换     │
│  3. Sessionizer    : 按「应用 + 对象 + 静默间隔」切分独立事件块     │
│  4. Local Storage  : SQLCipher 加密落盘，原始流默认 7 天自动焚毁    │
│  5. AI Compiler    : 每小时微总结 -> 每日电报体编译 + 承诺提取      │
└───────────────────────────────┬────────────────────────────────────┘
                                │ Tauri IPC
                                ▼
┌────────────────────────────────────────────────────────────────────┐
│  [Layer 3: 桌面端 UI] (Tauri v2 + React + TypeScript)               │
│  • 系统托盘常驻 / 极简时间轴 / 颗粒度滑块 / 隐私黑名单与单条焚毁    │
└────────────────────────────────────────────────────────────────────┘
```

---

## 3. 核心模块详细设计

### M1. Weasel 采集层（Windows 专属改造点）
*   **基础底座**：Fork 官方 **Weasel（小狼毫）**，预集成社区维护最成熟的 **雾凇拼音（rime-ice）**，并默认配置好现代输入习惯（Shift 切中英、模糊音开关、极简候选窗皮肤），确保用户装上即可替代搜狗/微软拼音。
*   **埋点位置（关键）**：
    *   Weasel 由注入各软件的 TSF 前端（`weasel.dll`）与统一处理词库的中心进程（`WeaselServer.exe`）组成。
    *   **采集钩子必须植入 `WeaselServer.exe` 的 `RimeWithWeaselHandler`（`Commit` 上屏提交逻辑处）**。这样全局只有一个中心进程与 Rust Daemon 通信，彻底规避 32/64 位进程混杂、浏览器沙盒拦截 IPC 以及宿主崩溃风险。
*   **IPC 通信协议（Named Pipe JSON）**：
    *   管道路径：`\\.\pipe\typeriary_ipc`（单向非阻塞写入，Daemon 未启动时静默降级）。
    *   数据包格式：
    ```json
    {
      "ts_ms": 1732950000123,
      "text": "这个接口我下午三点前改完发你",
      "backspace_count": 4,
      "duration_ms": 3200,
      "ime_mode": "zh"
    }
    ```

### M2. 语境引擎与对话对象嗅探（Context Engine & Sessionizer）
守护进程收到上屏事件后，毫秒级补齐当前上下文：
*   **L1 窗口元数据（通用）**：通过 Win32 API（`GetForegroundWindow` + `GetWindowTextW` + `QueryFullProcessImageNameW`）获取进程名与窗口标题，直接覆盖浏览器标签页、Slack、Teams、Cursor/VSCode 当前文件名。
*   **L2 聊天对象嗅探（Windows UIA 适配器）**：
    *   针对标题栏不显示联系人的客户端（Windows 版微信、飞书、钉钉），在 Rust 侧使用 `windows-rs` 调用原生 COM **UI Automation (UIA)** 接口，定向读取聊天窗口顶部标题栏节点，获取精确的 `peer_name`（人名/群名）。
    *   **性能优化**：禁止全树遍历。使用 Microsoft 官方工具 `Inspect.exe` 提前抓取各软件的节点路径，通过 `TreeScope_Children` 按层级定向查找；严格限制单次查询超时 **50ms**，并以窗口句柄（`HWND`）为 Key 做短时缓存。
    *   **防崩溃降级**：若软件改版导致节点路径失效，自动降级为 `[App名-会话ID]`，不报错。
*   **事件块切分（Sessionizer）**：
    *   当 `(process_name + peer_name/window_title)` 发生变化，或同一会话静默超过 **10 分钟**，即闭合当前 Session 并开启新 Session，将零碎上屏文本聚合为语义完整的事件块。

### M3. 隐私防火墙与本地假名置换（Privacy Shield）
在“客观准确”与“绝不泄密”之间建立三道防线：
1.  **密码框物理熔断**：Daemon 收到事件时，同步校验当前焦点控件的 **UIA `IsPassword` 属性** 及进程黑名单（如 1Password、KeePass、银行网银客户端）。命中则直接在内存中丢弃，绝不落盘。
2.  **正则强脱敏（Regex Scrubbing）**：落盘前即刻抹除 API Key（`sk-*`, `ghp_*`）、私钥、手机号、身份证号、银行卡号，替换为 `[SECRET]`。
3.  **本地双向假名映射（Entity Masking）**：
    *   发给云端 LLM 前，扫描 Session 中的 `peer_name`、用户自定义项目词表及敏感词，动态替换为代号（如：`张三 -> [P1]`，`核心项目X -> [Proj_A]`）。映射关系仅存于本地加密库，绝不上传。
    *   云端模型仅基于脱敏后的代号文本进行归纳；结果返回本地后，守护进程执行**无感逆向还原**，最终展示给用户的是真实人名与项目名。
4.  **数据生命周期**：原始上屏文本存入 `SQLCipher` 加密数据库，**默认保留 7 天自动物理清理**；仅长期保留脱敏压缩后的结构化摘要。

### M4. AI 记忆编译器（Memory Compiler）
采用**两阶段压缩链路**，兼顾 Token 成本与事实准确度（支持用户自带 OpenAI 兼容 API Key 或本地 Ollama）：
*   **Stage 1：小时级微总结（Micro-Summary）**
    *   每小时（或每积攒 2000 字）触发一次，将原始 Session 压缩为结构化 JSON 事实条目（过滤无意义寒暄与极短噪音，结合 `backspace_count` 标记高耗时/卡壳时段）。
*   **Stage 2：每日终极编译（Daily Compilation）**
    *   下班前或手动触发，将全天微总结编译为**“电报体”**日报（强制约束：禁止抒情、禁止官话拔高、禁止脑补，必须绑定时间与对象锚点）。
    *   **三档颗粒度滑块（Abstraction Dial）**：
        *   `brief`（极简/对外汇报版）：抹去人名与细节，仅保留业务动作。
        *   `sweet_spot`（甜点/默认复盘版）：保留 **时间段 + 软件 + 对象 + 核心事件与结论**。
        *   `evidence`（取证/回溯版）：附带关键数字、报错词、承诺时间点。
    *   **隐形承诺提取（Zero-Effort Todo）**：独立提取用户打出的“晚点发你 / 明天给 / 周三前改完”类句式，展示在日报底部作为防遗忘提醒。

---

## 4. 核心数据结构（SQLCipher 草案）

```sql
-- 1. 原始事件流（7天 TTL 自动物理清理）
CREATE TABLE raw_events (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id      TEXT NOT NULL,
    timestamp_ms    INTEGER NOT NULL,
    committed_text  TEXT NOT NULL,          -- 已过正则脱敏的文本
    backspace_count INTEGER DEFAULT 0,      -- 击键韵律指标
    duration_ms     INTEGER DEFAULT 0
);

-- 2. 语境会话块（Sessionizer 聚合产物）
CREATE TABLE context_sessions (
    session_id      TEXT PRIMARY KEY,
    process_name    TEXT NOT NULL,          -- 如 WeChat.exe, Cursor.exe
    window_title    TEXT,
    peer_name       TEXT,                   -- UIA 嗅探到的聊天对象 / 代码文件名
    start_time_ms   INTEGER NOT NULL,
    end_time_ms     INTEGER NOT NULL,
    micro_summary   TEXT,                   -- Stage 1 生成的 JSON 事实摘要
    is_ignored      BOOLEAN DEFAULT 0       -- 用户手动拉黑/忽略标记
);

-- 3. 本地假名映射表（仅存本地，绝不上传云端）
CREATE TABLE entity_mappings (
    token           TEXT PRIMARY KEY,       -- 如 [P1], [Proj_A]
    real_value      TEXT NOT NULL UNIQUE,   -- 如 张三
    entity_type     TEXT NOT NULL           -- PERSON / PROJECT / CUSTOM
);

-- 4. 每日编译产出
CREATE TABLE daily_reports (
    report_date      TEXT PRIMARY KEY,      -- YYYY-MM-DD
    content_brief    TEXT,                  -- 极简档 Markdown
    content_sweet    TEXT,                  -- 甜点档 Markdown
    content_detail   TEXT,                  -- 取证档 Markdown
    commitments_json TEXT,                  -- 提取的待办承诺列表
    updated_at_ms    INTEGER NOT NULL
);
```

---

## 5. 分阶段开发排期（4 周交付 Windows MVP）

| 阶段 | 周期 | 核心交付物（Windows 首发） | 验收标准（DoD） |
| :--- | :--- | :--- | :--- |
| **P1: Weasel 采集底座** | Week 1 | • Fork Weasel 并预打包 `rime-ice`<br>• 在 `WeaselServer.exe` 植入 `Commit` 钩子 + Named Pipe 推送<br>• Rust Daemon 基础框架 + SQLCipher 落盘 | 替换日常输入法打字零卡顿；密码框自动熔断；本地加密库实时看到干净上屏文本。 |
| **P2: UIA 嗅探与切块** | Week 2 | • Win32 活跃窗口标题与进程名抓取<br>• 微信、飞书、Cursor/VSCode 的 Windows UIA 适配器<br>• Sessionizer 事件块切分逻辑 | 微信切人、飞书切群、Cursor 切文件时，准确生成带 `peer_name` 的独立 Session。 |
| **P3: 隐私盾与 AI 编译** | Week 3 | • 正则脱敏 + 本地 `[P1]` 假名双向映射<br>• Stage 1（小时微总结）& Stage 2（电报体日报 + 承诺提取） | 抓包确认发往云端 API 无真实人名与密钥；一键生成三档颗粒度日报。 |
| **P4: 桌面 UI 与内测** | Week 4 | • Tauri v2 + React/TS 极简主界面（托盘常驻）<br>• 颗粒度滑块、应用/联系人黑名单、单条焚毁<br>• NSIS / WiX 打包 `.exe` 一键安装（含 TSF 注册） | 3 分钟完成安装、切换小狼毫、填 API Key 并跑通全天日报闭环，开启团队自用。 |

*(注：macOS 版 Squirrel 适配顺延至 P5，Rust Daemon 核心与 Tauri UI 层 90% 代码可直接复用。)*

---

## 6. Windows 专属工程风险与规避方案

1.  **UIPI 权限隔离（管理员权限窗口）**
    *   **风险**：在“以管理员身份运行”的终端或 IDE 中打字时，普通权限的 Rust Daemon 读取窗口标题或接收高权限进程数据时可能被系统拦截。
    *   **规避**：Named Pipe 创建时配置允许低/中完整性级别写入的安全描述符（DACL）；遇无法读取标题的提权窗口，Daemon 自动降级记录为 `[Elevated-App]`，绝不报错阻塞。
2.  **聊天软件改版导致 UIA 嗅探失效**
    *   **风险**：微信、飞书大版本更新可能调整界面控件树层级。
    *   **规避**：将各软件的 UIA 节点路径抽离为独立的 JSON 规则配置文件，支持热更新，无需重新编译客户端即可快速修复。
3.  **输入法体验不过关导致弃用**
    *   **风险**：自研词库体验差，用户坚持不到一天就会切回搜狗/微软拼音。
    *   **规避**：严格依赖社区成熟的 `rime-ice` 方案，并在安装器中默认做好词库部署（Deploy），做到真正的“装完即用”。
4.  **AI 总结产生幻觉或官话连篇**
    *   **风险**：零碎的“好的”“收到”被大模型过度脑补成宏大工作成果。
    *   **规避**：Prompt 强制采用 Few-Shot 范例锁定“客观电报体”；每个 Session 附带字数权重与时长，字数过少的会话自动降权或折叠。