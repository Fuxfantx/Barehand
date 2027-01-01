<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/barehand-dark.png">
    <img src="docs/assets/barehand-light.png" width="490" alt="Barehand. Give the model a barehand!">
  </picture>
</p>

<p align="center"><a href="README.md">English</a> · <strong>简体中文</strong></p>

# Barehand

**为 Windows 11 原生打造的智能体工作台。模型用 PowerShell 做事，自己管理上下文。**

你可以在对话里提出需求，看到模型执行的命令，再对照右侧的文件差异检查结果。Barehand 给模型一个 Shell 工具、一份能自行编辑的上下文和用量信息。你看到的会话日志单独保存，即便模型精简了上下文，你仍能翻看之前的对话和命令输出。

Barehand 是受 [Microsoft FreeHand](https://github.com/microsoft/FreeHand) 启发的独立 Rust 实现。桌面应用、无界面任务、面向编辑器的 ACP 智能体和 MCP 客户端共用一个可执行文件。运行 Barehand 本身不需要安装 Electron、Node.js 或 Python。

[快速上手](#快速上手) · [连接模型](#连接模型) · [命令行](#命令行) · [数据与安全](docs/data-and-security.md) · [文档导航](docs/README.md#中文阅读指南)

> [!WARNING]
> **Barehand 没有沙箱。** 在桌面应用和无界面委托模式下，模型以你的 Windows 用户权限运行命令，不会每条都弹窗确认。处理陌生仓库时，请使用一次性虚拟机或权限受限的独立账户。检查点无法撤销网络请求、泄露的密钥或所有文件改动。

## 45 秒看懂 Barehand

https://github.com/user-attachments/assets/a97b5bee-2f11-4f35-ab94-335c85db022a

## 快速上手

1. 本仓库只提供源码。请在 Windows 11 上[自行构建 Barehand](#从源码构建)，再运行 `barehand.exe`。
2. 按 `Ctrl+,` 打开 **设置 → 模型**，添加连接并选择模型。如果没有自动获取到上下文窗口大小，请按服务商提供的数值填写。
3. 打开一个可信的项目文件夹。第一次可以试试这样一个容易验收的小任务：

   > 找到这个项目解析命令行参数的位置。为缺少参数的情况补一个测试，运行相关测试，然后告诉我改了什么。

4. 展开对话里的工作记录，查看实际命令与输出。打开 **工作台 → 改动** 检查文件差异。按 `Esc` 停止当前回合，按 `Ctrl+F` 搜索本次对话。

Barehand 优先使用 PowerShell 7，未安装时使用 Windows PowerShell 5.1。文件检查点和 Git 操作需要 [Git for Windows](https://git-scm.com/download/win)。只有工作台中的浏览器标签页使用系统 WebView2 运行时，桌面界面由原生程序绘制。

## 连接模型

| 你已有的服务 | 在“设置 → 模型”中选择 |
| --- | --- |
| ChatGPT 或 GitHub Copilot 账户 | **ChatGPT** 或 **GitHub Copilot**。按提示登录，再选择账户可用的模型。 |
| Google Cloud 项目 | **Vertex AI** 或 **Vertex AI Claude**。填写服务地址，配置获授权的 Google Cloud 身份。 |
| API 密钥、模型网关，或 Ollama、LM Studio 等本地服务 | **Custom API（自定义 API）**。填写基础地址，选择 OpenAI Chat Completions、OpenAI Responses 或 Anthropic Messages 协议，再获取模型列表或手动填写模型 ID。 |

每个连接可以使用不同的地址、模型列表和推理强度。工作途中切换模型，从下一次请求开始生效。更多设置见[使用指南](docs/user-guide.md)，不同服务的限制见[兼容性说明](docs/limitations-and-differences.md)。

## 在对话中工作

| 想做什么 | 怎么操作 |
| --- | --- |
| 看模型现在还记得什么 | **上下文**展示实际发送给模型的记录，**会话日志**保留之前的对话。 |
| 另问一个问题，不打断主线 | 输入问题后按 `Ctrl+Enter` 发起**过问（Side Chat）**。[上游的 `/btw` 不在 Barehand 的实现范围内](docs/limitations-and-differences.md#moving-to-barehand)。输入框为空时，这个快捷键可执行预设的笔记任务，可能写入 `AGENTS.md`。 |
| 查看命令或手动接管 | 按 `Ctrl+J` 打开终端。默认情况下，你和模型共用一个 PowerShell 会话。 |
| 从某个回答尝试另一种思路 | 在该回答处分支。对话历史分开，但两个会话仍使用**同一工作文件夹**。 |
| 撤回修改或重问 | 工作台的**改动**只处理文件；对话中的**撤回**会把历史退到一条用户消息，还可以选择同时恢复文件。 |
| 找其他对话或命令 | 按 `Ctrl+K` 快速切换，或在输入框键入 `/` 浏览命令。 |

会话默认保存在 `%USERPROFILE%\.barehand`。环境变量 `BAREHAND_HOME` 可以指定其他数据目录，但不会改变 Windows 权限，也不会隔离系统凭据。迁移前请分别备份项目文件和[会话数据](docs/data-and-security.md)。

## 命令行

在可执行文件所在目录打开 PowerShell：

```powershell
.\barehand.exe --help          # 查看参数和本机已配置的模型
.\barehand.exe -d .\task.json  # 执行一个回合，结果写回上下文文件
.\barehand.exe --acp           # 通过标准输入输出为编辑器提供 ACP v1 服务
.\barehand.exe -u files        # 列出已配置的 files 服务器提供的 MCP 工具
```

`-d` 接收已有的 UTF-8 JSON 文件，不是直接接收一句提示词。执行结果写回原文件，不从标准输出返回。[命令行与集成](docs/cli-and-integrations.md)提供了可运行的示例、退出码和权限说明。

## 从源码构建

在 Windows 11 上通过 [rustup](https://rustup.rs/) 安装 Rust，并安装目标架构对应的 MSVC C++ 生成工具和 Windows SDK。在仓库根目录运行：

```powershell
cargo build --locked --release -p barehand-app
.\target\release\barehand.exe
```

仓库已固定 Rust 工具链版本，Cargo 默认按本机工具链架构构建。交叉编译和本地测试请参阅[开发与测试](docs/development.md)。想了解代码结构，可以先看[架构导览](docs/architecture.md)。

在构建命令后加 `--features fiatlux` 可预览本地 GGUF 扫描与模型设置（设置 → Fiatlux）。目前尚不能进行本地推理。

## 问题反馈

本仓库暂不接受外部 Pull Request。如果你发现了 Bug，欢迎在 [GitHub Issues](https://github.com/Fuxfantx/Barehand/issues) 里说明[复现步骤](CONTRIBUTING.md#reporting-a-bug)。涉及安全漏洞时，请[私下报告](SECURITY.md)。

## 许可与致谢

[MIT 许可证](LICENSE-MIT) · [版权声明](NOTICE) · [来源说明](ATTRIBUTION.md) · [第三方许可](LICENSES/)

Barehand 根据 MIT 许可证改编了 FreeHand 的部分设计和美术素材。本项目独立开发，与 Microsoft、FreeHand 项目、SolidCraft 或模型服务商没有隶属或背书关系。上游基准测试结果不代表 Barehand 的表现。
