# MeshDesk 代码变更与文档同步规范

> 遵循 Docs-as-Code 核心原则：文档与代码在同一 PR 内同步评审与合入；机器可验证的外部契约由自动化测试硬锁死，人类只评审概念与行为叙事。

## 1. 分级强制规则

| 级别 | 适用对象 | 执行机制 | 是否允许豁免 |
| :--- | :--- | :--- | :--- |
| **Tier 1：硬契约门禁** | CLI 公开参数与环境变量、配置文件模板、远控窗口热键、版本号一致性、ADR/文档索引、已删除旧架构术语防回流 | `cargo test --workspace` 内置契约守卫测试（`doc_contract_tests`），失败直接阻塞合并 | **禁止豁免** |
| **Tier 2：条件路径门禁** | 通信协议、配置 Schema、中继部署脚本、安装包配置，以及 `feat:`/`feat!:` 新增用户可见行为 | `.github/workflows/docs-check.yml`（`Docs Sync Gate`），未同步文档且无有效豁免说明时直接阻塞合并 | **允许显式豁免**（须写明具体原因） |
| **Tier 3：协作与评审基线** | 纯内部重构、性能优化、Clippy/格式修复、不改变外部行为的 Bugfix | `.github/pull_request_template.md` 自检 + `AGENTS.md` 协作基线 | 默认豁免，无需碰文档 |

## 2. 代码路径 → 必更文档映射矩阵

| 源码路径 / 契约源 | 级别 | 必须同步的文档 / 模板 | 校验方式 |
| :--- | :--- | :--- | :--- |
| `crates/meshdesk/src/main.rs`（`struct Args` 非隐藏参数与 `MESHDESK_*` 环境变量） | Tier 1 | `docs/USAGE.md`（命令行参数表） | `clap::CommandFactory` 单元测试断言所有公开长参数与环境变量出现在参数总表 |
| `crates/meshdesk-transport/src/config.rs`（`AppConfig` / `HostProfile` / `ClientProfile`） | Tier 1 + Tier 2 | `meshdesk.toml.example` / `docs/USAGE.md` | 单元测试 `toml::from_str::<AppConfig>` 校验模板合法性 + `Docs Sync Gate` 路径门禁 |
| `crates/meshdesk/src/app/` & `state/`（远控热键定义） | Tier 1 | `docs/USAGE.md`（远控窗口快捷键章节） | 单元测试断言跨平台修饰键（`右 Option` / `右 Ctrl`）与核心功能键（`K` / `W`）均有文档记录 |
| `Cargo.toml` / `packaging/windows/meshdesk.iss` / `packaging/macos/Info.plist` | Tier 1 | `README.md`（下载直链统一使用 `releases/latest/download/` 永久链接） | `Build & Release` 的 `verify-version` + 单元测试防旧版本直链与过期术语回流 |
| `docs/adr/*.md` | Tier 1 | `README.md`（文档导航）与 `GLOSSARY.md`（引入新领域术语时） | 单元测试断言 `docs/adr/` 下全部 `.md` 文件名与核心 `docs/*.md` 均被 `README.md` 索引 |
| `crates/meshdesk-proto/src/**` | Tier 2 | `GLOSSARY.md` 或 `README.md` | `Docs Sync Gate` 路径门禁 |
| `deploy/relay/**`、`packaging/**` | Tier 2 | `docs/RELAY_DEPLOYMENT.md` 或 `README.md` | `Docs Sync Gate` 路径门禁 + `CI Gate` 中继 compose 同步检查 |
| `crates/meshdesk/src/**`（仅 `feat:` / `feat!:` PR） | Tier 2 | `README.md` 或 `docs/USAGE.md` | `Docs Sync Gate` 路径 + PR 标题前缀门禁 |

## 3. 豁免边界与反架空机制

1. **合法豁免范围（仅限 Tier 2）**：
   - 纯内部重构、Clippy/格式修复、依赖小版本升级、构建脚本内部修复（不改变用户安装、配置或使用方式）；
   - 仅修复既有缺陷且行为完全符合既有文档描述的 Bugfix。
2. **显式豁免语法（强制填写非空、非占位原因）**：
   - 在 **PR 描述正文（HTML 注释外）** 或 **任一提交说明（Commit Trailer）** 中单独一行写明：
     ```text
     Docs-Exempt: <具体原因，例如：仅调整容器内部构建缓存，未改变部署命令与端口>
     ```
   - `Docs Sync Gate` 在匹配前会先剥离所有 `<!-- ... -->` HTML 注释，并拒绝 `<...>` 占位文本或空原因，防止 PR 模板默认注释静默绕过门禁。
3. **反架空机制**：
   - Tier 1 契约测试直接校验参数总表、环境变量、配置解析结果与文件名，并拦截已删除旧术语回流；
   - `.github/workflows/docs-check.yml` 独立于 `.github/workflows/ci.yml` 的 `paths-ignore: ["**.md"]`，确保纯文档 PR 与混合 PR 均受门禁覆盖。
