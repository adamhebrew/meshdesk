## 变更摘要

<!-- 简述本次改动的目标、核心变更与验证方式 -->

## 文档同步自检（详见 `docs/DOCS_POLICY.md`）

- [ ] **Tier 1 契约一致**：CLI 参数与环境变量（`docs/USAGE.md`）、`meshdesk.toml.example`、远控热键、ADR/文档索引已与代码同步（由 `cargo test --workspace` 强制校验）
- [ ] **Tier 2 行为同步**：如涉及协议（`meshdesk-proto`）、配置 Schema（`config.rs`）、部署/打包（`deploy/`、`packaging/`）或用户可见新特性（`feat:`），已同步更新 `README.md` / `docs/USAGE.md` / `docs/RELAY_DEPLOYMENT.md` / `GLOSSARY.md`
- [ ] **豁免声明（仅限 Tier 2 纯内部改动）**：已在下方非注释区填写 `Docs-Exempt: <具体原因>`

<!-- 若本次为纯内部改动无需改文档，请删除本注释并在正文独立一行写明具体原因（注释内示例不会生效）：
Docs-Exempt: <填写具体原因>
-->
