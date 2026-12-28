# Security

Barehand runs PowerShell as the signed-in Windows user. The desktop and delegate interfaces do not ask for approval before each command. A working directory is not a security boundary. Use a disposable VM or a separate restricted account when you do not trust a project, a model endpoint or a tool server. Changing `BAREHAND_HOME` does not isolate credentials or restrict access to files.

Read [Data, backup and security](docs/data-and-security.md) for the scope of file recovery, hooks, credential storage and browser profiles. Building and running Barehand does not require installing a certificate.

## Reporting a vulnerability

Please report vulnerabilities privately. Use **Security → Report a vulnerability** on GitHub when available, or contact a repository maintainer directly. Keep sensitive details out of public issues and commits. Include:

- the version or commit, Windows version and architecture;
- the affected interface and a minimal reproduction using synthetic files and accounts;
- what was exposed or changed, what you expected, and any mitigation you have tested.

Remove credentials, real transcripts, private URLs and personal paths from reports. If a credential was exposed, revoke or rotate it with its provider before sharing diagnostics. A redacted report is more useful than a complete profile dump.
