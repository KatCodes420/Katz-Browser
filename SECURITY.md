# Security Policy

Katz Browser is in the planning / pre-implementation stage. No production browser build is currently supported by this blueprint.

## Reporting a vulnerability

Do not publish an unpatched vulnerability or exploit details in a public issue. Before the first public alpha, maintainers should configure a monitored security contact and enable GitHub private vulnerability reporting. Until that exists, do not assume public issue tracking is a secure disclosure channel.

## Release security requirements

- Treat every web page, JavaScript program, document, media file, font, and compatibility rule as hostile input.
- Keep all website JavaScript in sandboxed, low-privilege renderer processes; never expose privileged browser services or profile secrets directly.
- Broker Web APIs and validate profile/Space/session/origin context at the privileged side of IPC.
- Block known malvertising/tracker resources and sandbox third-party frames. Remember that a third-party script tag executes with the embedding page's privileges.
- Ship the initial JavaScript runtime as an interpreter without JIT; any later JIT requires W^X enforcement, fuzzing, and an independent security review.
- Follow [the JavaScript security model](docs/javascript-security.md) for detailed implementation and release gates.
- Establish renderer sandboxing, site isolation, and strict IPC before executing arbitrary web scripts.
- Use memory-safe implementation practices and review every unsafe FFI boundary.
- Use vetted TLS and cryptographic libraries; do not invent cryptography.
- Fuzz parsers, decoders, protocol state machines, and IPC.
- Generate and publish an SBOM; pin and review dependencies and their licenses.
- Sign release artifacts and update manifests; implement rollback protection.
- Publish security-relevant changes and supported engine/spec revisions.
- Enforce profile/Space/session identity in storage, process reuse, renderer IPC, network authentication, permissions, downloads, and compatibility services.
- Ghost Mode must not have a persistent-profile write capability; verify this with file-system instrumentation and crash/restart tests.
- Multi Mode must be tested for same-origin cross-Space cookie, storage, worker, authentication, and permission isolation.
- Do not claim forensic erasure, network anonymity, or OS passkey separation without evidence.
- Never ship with known critical vulnerabilities unresolved.
