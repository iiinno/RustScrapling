# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.3.x` | Yes |
| `< 0.3.0` | No (please upgrade to `0.3.0+`) |

## Reporting a Vulnerability

Please do **not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via [GitHub Security Advisories](https://github.com/iiinno/RustScrapling/security/advisories/new) with:

- A clear description of the issue and affected crate/command
- Minimal reproduction steps or proof-of-concept
- Potential impact (e.g., SSRF bypass, path traversal, credential leak, memory exhaustion)

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.

## Security & Responsible Use Boundaries

- **TLS verification** is always enabled by default across HTTP and installer transports.
- **SSRF & DNS rebinding guards** block private/loopback/link-local targets unless explicitly opted in for local testing.
- **Auth Vault** stores credentials encrypted locally and is designed strictly for user-authorized sessions.
- **No anti-bot evasion / CAPTCHA bypass**: RustScrapling does not ship automated CAPTCHA solvers or WAF-bypass exploits; authenticated or challenge-gated flows use explicit user-controlled browser handoff (`auth handoff`).
