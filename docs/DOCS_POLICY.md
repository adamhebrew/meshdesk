# MeshDesk 代码变更与文档同步规范

> 遵循 Docs-as-Code 核心原则：文档与代码在同一 PR 内同步评审与合入；机器可验证的外部契约由自动化测试硬锁死，人类只评审概念与行为叙事。

## 1. 分级强制规则

| 级别 | 适用对象 | 执行机制 | 是否允许豁免 |
| :--- | :--- | :--- | :--- |
| **Tier 1：硬契约门禁** | CLI 公开参数、配置文件结构与模板、远控窗口热键、版本号一致性、ADR 索引 | `cargo test --workspace` 内置契约守卫测试（`doc_contract_tests`），失败直接阻塞合并 | **禁止豁免** |
| **Tier 2：条件路径门禁** | 通信协议、中继部署脚本、安装包配置、以及 `feat:`/`feat!:` 新增用户可见行为 | `.github/workflows/docs-check.yml`（`Docs Sync Gate`），未同步文档且无豁免说明时直接阻塞合并 | **允许显式豁免**（须写明具体原因） |
| **Tier 3：协作与评审基线** | 纯内部重构、性能优化、Clippy/格式修复、不改变外部行为的 Bugfix | `.github/pull_request_template.md` 自检 + `AGENTS.md` AI 协作硬条款 | 默认豁免，无需碰文档 |

## 2. 代码路径 → 必更文档映射矩阵

| 源码路径 / 契约源 | 级别 | 必须同步的文档 / 模板 | 校验方式 |
| :--- | :--- | :--- | :--- |
| `crates/meshdesk/src/main.rs`（`struct Args` 非隐藏参数） | Tier 1 | `README.md`（命令行参数表） | `clap::CommandFactory` 单元测试断言所有公开长参数出现在 `README.md` |
| `crates/meshdesk-transport/src/config.rs`（`AppConfig` / `HostProfile` / `ClientProfile`） | Tier 1 | `meshdesk.toml.example` | 单元测试使用 `toml::from_str::<AppConfig>` 校验模板合法性并检查关键配置节 |
| `crates/meshdesk/src/client_app.rs`（远控热键定义） | Tier 1 | `README.md`（远控窗口快捷键章节） | 单元测试断言跨平台修饰键（`右Option` / `右Ctrl`）与核心功能键（`K` 等）均有文档记录 |
| `Cargo.toml` / `packaging/windows/meshdesk.iss` / `packaging/macos/Info.plist` | Tier 1 | `README.md`（下载直链统一使用 `releases/latest/download/` 永久链接） | `Build & Release` 的 `verify-version` + 单元测试防旧版本直链漂移 |
| `docs/adr/*.md` | Tier 1 | `README.md`（架构决策索引）与 `GLOSSARY.md`（引入新领域术语时） | 单元测试断言 `docs/adr/` 下全部 `.md` 文件名均被 `README.md` 索引 |
| `crates/meshdesk-proto/src/**` | Tier 2 | `GLOSSARY.md` 或 `README.md` | `Docs Sync Gate` 路径门禁 |
| `deploy/relay/**`、`packaging/**` | Tier 2 | `README.md`（部署与安装章节） | `Docs Sync Gate` 路径门禁 + `CI Gate` 中继 compose 同步检查 |
| `crates/meshdesk/src/**`（仅 `feat:` / `feat!:` PR） | Tier 2 | `README.md`（核心特性 / 排查章节） | `Docs Sync Gate` 路径 + PR 标题前缀门禁 |

## 3. 豁免边界与反架空机制

1. **合法豁免范围（仅限 Tier 2）**：
   - 纯内部重构、Clippy/格式修复、依赖小版本升级、构建脚本内部修复（不改变用户安装、配置或使用方式）；
   - 仅修复既有缺陷且行为完全符合既有文档描述的 Bugfix。
2. **显式豁免语法（强制填写非空原因）**：
   - 在 **PR 描述正文** 或 **任一提交说明（Commit Trailer）** 中单独一行写明：
     ```text
     Docs-Exempt: <具体原因，例如：仅调整容器内部构建缓存，未改变部署命令与端口>
     ```
   - 仅写 `Docs-Exempt:` 而无实质原因将被门禁拒绝。
3. **反架空机制**：
   - Tier 1 契约测试直接校验参数名、配置解析结果与文件名，在文档末尾增删空格无法绕过；
   - `.github/workflows/docs-check.yml` 独立于 `.github/workflows/ci.yml` 的 `paths-ignore: ["**.md"]`，确保纯文档 PR 与混合 PR 均受门禁覆盖。

## 4. 客观验收标准

1. **正样本（必须红灯拦截）**：
   - 在 `crates/meshdesk/src/main.rs` 临时新增未写入 `README.md` 的公开参数 → `cargo test --workspace` 必须失败并打印缺失参数名；补入 `README.md` 后立即转绿。
   - 破坏 `meshdesk.toml.example` 的 TOML 语法或字段类型 → `cargo test --workspace` 必须失败。
   - 发起 `feat:` PR 修改 `crates/meshdesk-proto/src/lib.rs` 且不改文档、无 `Docs-Exempt:` 原因 → `Docs Sync Gate` 必须失败。
2. **负样本（必须绿灯不误杀）**：
   - 发起 `fix:` 或 `refactor:` PR 仅修改内部实现（未改对外契约）→ Tier 1 与 Tier 2 均直接通过。
   - 在 PR 正文或提交尾注写明 `Docs-Exempt: <具体原因>` → `Docs Sync Gate` 打印审计理由并放行。
3. **性能与规范基线**：
   - `actionlint` 零警告；`Docs Sync Gate` 耗时 `< 15s`；三平台 `CI Gate` 全绿。
