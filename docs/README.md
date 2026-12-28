# Barehand documentation

[English overview](../README.md) · [简体中文介绍](../README.zh-CN.md) · [中文阅读指南](#中文阅读指南)

## Using Barehand

1. [Start a conversation](user-guide.md) — connect a model, choose a working folder and review changes. Includes keyboard shortcuts and troubleshooting.
2. [Protect and recover your work](data-and-security.md) — understand privileges, back up sessions and projects, and recover a damaged profile.
3. [Use the command line or an editor](cli-and-integrations.md) — prepare a task transcript, interpret exit codes, connect an ACP client or call an MCP tool.
4. [Check compatibility and limits](limitations-and-differences.md) — what differs from FreeHand, what checkpoints omit and when a browser tab reloads.

## Building and maintaining Barehand

- [Development and tests](development.md) → [Architecture](architecture.md) → [Working on your own copy](../CONTRIBUTING.md#working-on-your-own-copy)
- [Vendored UI patches](../vendor/README-solidcraft.md) · [Local packaging and artwork](packaging-and-brand.md)
- [Bug reports](../CONTRIBUTING.md#reporting-a-bug) · [Security reports](../SECURITY.md) · [License](../LICENSE-MIT) · [Notices](../NOTICE) · [Attribution](../ATTRIBUTION.md)

## 中文阅读指南

首次使用请从[中文首页](../README.zh-CN.md)开始。下面的专题文档以英文维护，可按要解决的问题查阅：

- **怎样连接模型、查看差异、撤回修改？** [使用指南](user-guide.md)介绍了常用操作。工作台里的 **Changes** 处理文件修改，**Rewind** 处理对话历史，也可选择恢复文件。**Branch** 只分开对话历史，不会复制项目文件夹。
- **怎样备份和换机？** [数据与安全](data-and-security.md)说明了数据目录、凭据和权限。会话日志（journal）和模型上下文（transcript）是两份数据。项目源码也要另行备份，不能只复制应用目录。
- **怎样接入编辑器或脚本？** [命令行与集成](cli-and-integrations.md)给出了 JSON 任务示例、退出码、ACP 和 MCP 用法。
- **哪些操作有风险？** 模型运行 PowerShell 时使用你的账户权限。请先读[使用限制](limitations-and-differences.md)，不要把工作目录或检查点当成沙箱。
- **怎样自行构建和修改？** 先看[开发与测试](development.md)，再按[架构导览](architecture.md)定位代码。
- **怎样反馈问题？** 本仓库不再接受外部 Pull Request。发现 Bug 时，请在 Issue 里说明[复现步骤](../CONTRIBUTING.md#reporting-a-bug)。涉及安全漏洞时，请[私下报告](../SECURITY.md)。
