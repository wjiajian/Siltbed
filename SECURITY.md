# Security Policy

## Scope & Threat Model

Siltbed 的安全边界、跨 Agent 提示注入防护、本地 UDS 权限校验与端到端加密约束详见 [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md)。

请特别注意本项目的诚实边界：
- Siltbed 的信任门控与独立交互终端确认用于抵御**模型误操作与常规提示注入诱导**；
- 它**无法阻止同一操作系统用户账户下拥有完整 Shell 与文件系统写权限的恶意进程**直接读写 `~/.siltbed/` 或篡改配置。

## Reporting a Vulnerability

如发现安全漏洞（例如提示注入绕过 `bootstrap` 信任门控、脱敏引擎 ReDoS/DFA 绕过、墓碑复活已删敏感对话、UDS 权限校验失效或 E2EE 密码学缺陷），请勿在公开 Issue 中直接披露利用细节，请通过仓库私密安全公告通道（GitHub Security Advisories）报告。
