# Contributing

Katz Browser is in the planning stage. Before code contributions are accepted, maintainers must choose a license, supported OS versions, Rust toolchain policy, coding standards, dependency policy, and security-review process.

## Engine independence

- Do not add or link Chromium/Blink/V8, Gecko/SpiderMonkey, WebKit/JavaScriptCore, CEF, Electron, Servo, Ladybird, a system WebView, or another browser/JS engine.
- Public specifications and test suites are encouraged. They are references and test material, not code to copy from another engine.
- Low-level dependencies (TLS/crypto, codecs, font shaping, GPU/OS APIs) require a written purpose, license review, security assessment, and SBOM entry.
- Never write cryptographic primitives or protocols from scratch.

## Engineering expectations

- Keep untrusted web content isolated from privileged browser UI and APIs.
- Add WPT/Test262 coverage or a documented reason when implementing standards behavior.
- Add privacy regression tests for every tracking or storage policy change.
- Include benchmark evidence for performance-sensitive changes.
- Fuzz parsers and state machines; add a regression test for every fixed crash or security bug.
- Document any new network request, update endpoint, dependency, or data collection.
- Avoid telemetry or remote services without an explicit product decision and privacy review.
- Compatibility rules must be narrow, reversible, signed, documented, and regression-tested.
