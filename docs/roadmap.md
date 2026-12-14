# Roadmap

A complete browser engine is a large, multi-year engineering effort. The roadmap prioritizes a trustworthy foundation and demonstrable milestones over pretending that a minimal renderer is already a Chrome replacement.

## Phase 0 — Product and engineering foundation

- [x] Competitive research and initial product requirements.
- [x] Independent-engine architecture decision.
- [x] Compatibility detection/repair design.
- [x] Privacy threat model and measurable release gates.
- [ ] Inspect the actual Katz-Browser repository and reconcile this blueprint with existing code and license.
- [ ] Choose license, supported OS versions, Rust toolchain, build language exceptions, maintainers, and code-review rules.
- [ ] Create dependency policy, SBOM process, spec ledger, security policy contact, and release signing plan.

**Exit criteria:** approved architecture decisions, clean build skeleton, dependency allowlist, threat model, and test harness plan.

## Phase 1 — Secure application and engine skeleton

- Build a native desktop shell with one window, tabs, address bar, and navigation state.
- Implement the browser-process/renderer-process boundary and sandbox before executing untrusted page scripts.
- Ensure browser UI, profile secrets, credentials, and privileged services never share a process with website JavaScript.
- Implement brokered, capability-based Web API access with profile/Space/session/origin validation.
- Implement origin/site model, navigation lifecycle, process manager, strict IPC, permissions, and crash recovery.
- Implement mandatory `BrowsingContextKey` and profile/Space/session identity before any persistent web storage API is exposed.
- Enforce fail-closed storage capabilities: ephemeral Ghost contexts cannot write to persistent profile storage.
- Implement HTTP(S) navigation with vetted TLS/certificate verification dependencies.
- Add structured diagnostics and a local developer/test mode.
- Establish CI, fuzzing harnesses, reproducible builds, and the standards ledger.

**Exit criteria:** the application navigates safely to a simple document; renderer cannot access privileged browser state; basic security boundaries are tested.

## Phase 2 — HTML, DOM, CSS, and static rendering

- Implement HTML tokenizer and tree builder against the WHATWG HTML standard.
- Implement core DOM nodes, events, mutation handling, and Web IDL binding foundation.
- Implement CSS syntax, cascade, selectors, core box model, block/inline formatting, text layout, painting, and hit testing.
- Integrate platform font shaping and image decoding through reviewed low-level libraries.
- Begin WPT automation and layout reftests.

**Exit criteria:** a measured HTML/CSS feature subset renders correctly; WPT results and unsupported features are published.

## Phase 3 — Original JavaScript runtime and interactive DOM

- Implement ECMAScript lexer, parser, AST, bytecode, interpreter, and memory management.
- Implement core built-ins and DOM/Web IDL bindings.
- Add promises, microtask queue, timers, modules, events, and Fetch integration in conformance-tested increments.
- Run Test262 continuously and publish pass rates by test category.
- Keep JIT out of scope until the interpreter and memory model are mature; ship the first runtime with an interpreter only.
- Run malicious-script, third-party script-tag, ad-frame sandbox, and renderer-compromise containment tests; see [JavaScript security model](javascript-security.md).

**Exit criteria:** a growing Test262 pass rate, working interactive test applications, and no privileged API exposure from renderer code.

## Phase 4 — Everyday web platform and privacy foundation

- Expand CSS layout (flexbox, grid, positioning, transforms, fonts, animations) and modern HTML forms/media.
- Implement cookies, cache, storage, CORS, CSP, workers, service workers, and core networking standards incrementally.
- Add site-state partitioning, tracker filtering, GPC, URL cleanup, permission controls, and privacy dashboard.
- Implement persistent Multi Mode Spaces with same-origin multi-account support and full per-Space storage/authentication/worker/permission separation.
- Implement Ghost Mode with RAM-backed or session-key-encrypted temporary storage, temporary downloads, no persistent history/autofill/password saves/sync/crash restore, and deterministic teardown.
- Add privacy regression tests, cross-site isolation tests, Ghost filesystem-write instrumentation, crash/cleanup tests, and cross-Space same-origin account-isolation tests.

**Exit criteria:** documented capability matrix for a curated set of real sites; two accounts remain logged in to the same origin across Spaces; Ghost leaves no Katz-managed browsing/session data in persistent profile storage after teardown; required privacy/security regression suites pass.

## Phase 5 — Compatibility diagnostics and repairs

- Build local diagnosis for UA blocking, missing Web APIs, JS/CSS failures, network errors, storage failures, media, and permission issues.
- Add a user-facing repair panel with evidence and confidence.
- Support temporary, origin-scoped Chrome-compatible identity mode and a limited set of safe compatibility aliases.
- Add signed declarative compatibility rule packs and site regression fixtures.
- Measure repair success and false positives; prefer upstream engine fixes where standards require them.

**Exit criteria:** real compatibility cases fixed inside Katz without another browser engine, with reversibility and privacy/security regression tests.

## Phase 6 — Performance, advanced platform support, and hardening

- Profile parsing, style, layout, JS, raster, compositing, networking, storage, and multi-tab workloads.
- Add incremental algorithms, parallel raster/decoding, retained display lists, background-tab policies, and measured memory optimization.
- Consider a tiered JIT only after the interpreter is stable, W^X is enforced, and code-generation security is independently reviewed.
- Add Strict Script Mode and an interpreter-only Hardened Script option, with clearly disclosed compatibility/performance trade-offs.
- Add audio/video, WebGL/WebGPU, WebAssembly, accessibility, and other features according to standards and user demand.
- Run fuzzers, sanitizers, chaos/crash tests, and independent security review.

**Exit criteria:** published performance data, security review findings resolved, and a reliable update/rollback path.

## Phase 7 — Public beta and maintenance

- Signed installers and signed update channel with rollback protection.
- Public privacy policy, dependency inventory, filter-list provenance, and reproducible benchmark reports.
- Publish a precise Ghost Mode limitations statement (OS swap/hibernation, network observers, websites and explicit exports) and Multi Mode limits (shared IP/device signals and OS-backed passkeys).
- Security disclosure process and vulnerability triage.
- Compatibility matrix by OS and feature, including known limitations.
- Release cadence tied to security and standards updates.

## Long-term expansion

- Optional Tor/proxy mode after a dedicated threat model and integration review.
- End-to-end encrypted sync only after a reviewed cryptographic design and clear user demand.
- Mobile ports as a separate project with platform-specific engine/security work.
