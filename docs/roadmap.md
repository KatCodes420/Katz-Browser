# Roadmap

Katz Browser is now an executable native desktop prototype. This roadmap tracks the transition from the original project blueprint to a working, secure, standards-oriented browser.

The phase requirements below describe the intended work. The following table records the current implementation status as of December 24, 2026.

## Current progress

| Phase | Status | Summary |
|---|---|---|
| 0 — Foundation | In progress | Original product and architecture plans exist. Repository documentation is being reconciled with the implementation. |
| 1 — Secure application and engine | In progress | Native shell and HTTP(S) loading exist. A single-window multi-tab shell is implemented and merged: tabs have independent browser sessions and renderer state, with tab creation, activation, closing, tab-strip UI, keyboard shortcuts, and active-tab event and rendering routing. An opt-in `--isolated-renderer` path uses a persistent child-renderer host, document transfer, bounded/versioned IPC, frames, resource requests, navigation, and context-bound HTML-video PCM frames and playback/status messages. The initial isolated HTML-video path has an automated integration test on WSL/Linux and native Windows. Windows uses parent-created AppContainer and Job Object restrictions. Linux now launches its child through a dedicated user namespace: it maps the browser host UID to namespace UID 0, maps the first delegated subordinate-GID range to namespace GID 0, clears inherited supplementary groups, drops all capabilities, locks no-root securebits, and sets `no_new_privs` before executing Katz. The launcher requires trusted util-linux tools, setuid `newuidmap`/`newgidmap`, and subordinate-ID delegation; missing prerequisites fail closed. The child verifies the maps and privilege state before IPC readiness, then applies Landlock, resource limits, and a targeted seccomp-BPF denylist. The namespace-aware descriptor test and all four Linux renderer smoke paths passed in WSL2. Both delegated cgroup attachment and CPU/memory enforcement tests also passed after namespace integration. The sandbox and GUI test binaries cross-compile for AArch64, but native ARM64 execution remains outstanding. Native Linux distribution/kernel coverage, macOS sandboxing, complete capability-scoped IPC, and site isolation remain incomplete. Normal GUI launch still uses the integrated in-process renderer. |
| 2 — HTML, DOM, CSS, rendering | Substantially partial | Original HTML parser, DOM, CSS, layout, rendering, scrolling, images, fonts, and a limited inline-video subset are implemented. HTML-video media transfer and playback controls are also integrated into the opt-in isolated renderer. |
| 3 — JavaScript runtime | Partial | Original Rust-based JavaScript interpreter and selected browser integrations exist. Full ECMAScript and Web API coverage remain outstanding. |
| 4 — Web platform and privacy | Early partial | Asynchronous networking, CORS handling, and limited media decoding/playback exist. The initial WebM/VP9/Opus HTML-video path is integrated into the opt-in isolated renderer; broader codec, device, and Web API coverage remains outstanding. Profiles, storage partitioning, Ghost Mode, and Multi Mode remain outstanding. |
| 5 — Compatibility diagnostics | Not started | Automated diagnosis, repair suggestions, and signed compatibility rules remain future work. |
| 6 — Performance and hardening | Partial foundation | Worker-based asynchronous processing and bounded media pipelines exist. Systematic benchmarking, fuzzing, and security review remain outstanding. |
| 7 — Public beta | Not started | Release packaging, signed updates, and public release operations remain future work. |

**Security warning:** Katz Browser is not yet a hardened browser. The default GUI still uses the integrated in-process renderer. The opt-in child-renderer path has a Windows AppContainer backend and an initial Linux user-namespace, Landlock, resource-limit, and seccomp backend exercised in WSL2. Linux maps the browser's host UID to namespace UID 0 and one delegated subordinate-GID range to namespace GID 0; it clears supplementary groups, drops all capability sets, locks no-root securebits, and sets `no_new_privs` before Katz starts. Its launcher requires trusted util-linux tools, setuid mapping helpers, and subordinate-ID delegation; unsupported configurations fail closed. Linux still uses a targeted seccomp denylist, not a complete syscall allowlist, and Landlock does not prevent every filesystem metadata operation. The child installs Landlock, resource limits, and seccomp after exec but before its IPC hello and document transfer. The namespace-aware descriptor test, renderer smoke tests, and delegated cgroup attachment/enforcement tests passed in WSL2. Native Linux distribution coverage and native ARM64 runtime validation remain outstanding. The sandbox and GUI test binaries compile for AArch64, but have not been run there. macOS and mobile sandbox backends are not implemented. Complete site isolation, a fully enforced capability-based broker, and profile/session separation also remain outstanding. Do not treat it as a secure environment for sensitive accounts or untrusted everyday browsing.

The detailed phase checklists below remain the target requirements. A feature should only be marked complete after its implementation and relevant tests have been verified.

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

## Ongoing security milestone — 1A: Isolated renderer hardening and integration

The ongoing security-hardening priority is to turn the opt-in renderer prototype into a properly enforced browser-process/renderer-process boundary. Do not make it the default browsing path until the platform sandbox and IPC security requirements are verified.

- [x] **Initial platform sandboxing:** implement the Windows AppContainer launch backend and an initial Linux user-namespace, Landlock/seccomp/resource-limit backend. Windows native integration tests and WSL2 Linux sandbox tests have passed. Linux now enters a mapped user namespace before Katz starts, clears supplementary groups, drops all capability sets, locks no-root securebits, and sets `no_new_privs`; the child verifies the identity maps and privilege state before IPC. The launcher requires trusted util-linux binaries, setuid `newuidmap`/`newgidmap`, and subordinate-ID delegation, and fails closed if they are unavailable. The namespace-aware descriptor/credential regression test passed when explicitly run. The two delegated cgroup attachment/enforcement tests also passed when explicitly run through the new namespace-aware launcher inside a temporary delegated WSL2 systemd service. The December 23, 2026 WSL/Linux and native Windows workspace runs completed without failures. Per-platform test totals and ignored-test details are recorded in `implementation-status.md`.
- [x] **AArch64 compile coverage:** cross-compilation of `katz-sandbox` and `katz-gui`, including both test-binary sets with `--no-run`, passed. These checks do not execute the binaries; native ARM64 runtime validation remains outstanding.
- [ ] **Platform coverage:** validate Linux on native distributions and kernels, repeat delegated cgroup CPU/memory enforcement on native Linux, and implement the macOS backend before supporting isolated rendering there. WSL2 delegated cgroup attachment, CPU throttling, and memory OOM enforcement have passed. Unsupported platforms must fail closed.
- [ ] **Windows validation:** continue regression testing of AppContainer document-transfer policy, required resource access, process identity, teardown, resource limits, and failure behavior.
- [ ] **IPC authorization:** validate document-context identity on every renderer request, navigation transition, frame, and response. Keep browser-only capabilities outside the renderer.
- [ ] **Lifecycle and reliability:** add startup-timeout coverage and broader malformed-message/fuzz testing. Document-context commit and abort now retire stale resource requests; broker cancellation is context-bound, suppresses already-queued completions, and rejects request-ID replay. The native Windows crash-recovery regression script also passed. Startup-timeout policy and broader platform coverage remain outstanding.
- [ ] **Renderer rollout:** keep the existing in-process path available during development. Switch the normal GUI path only after platform-specific sandbox and security acceptance criteria pass.
- [ ] **Feature parity:** build a repeatable comparison suite for both renderer paths covering text, CSS, forms, JavaScript events, links, images, navigation, and scrolling.
- [x] **Initial HTML-video integration:** the child renderer discovers HTML video elements, requests media through the browser broker, decodes VP9 frames and Opus audio, and sends bounded, context-bound interleaved f32 PCM frames to the browser host for trusted audio-device output. Automated coverage verifies media transfer, frame progression, Play/Pause, seeking while paused and playing, and broker requests. The integration test passes in the default WSL/Linux and native Windows workspace suites. Native Windows manual playback and control checks also passed. The automated test uses a synthetic audio clock rather than a physical audio device.
- [ ] **Expanded media parity:** broaden container/codec and HTML media support; validate audio-device output and A/V synchronization across more platforms and devices; and cover resource failures, cancellation, and navigation during playback.
- [ ] **Compatibility benchmarks:** retain simple local test pages and a small set of real sites. Revisit YouTube after meaningful engine milestones rather than introducing site-specific workarounds prematurely.

**Milestone exit criteria:**

1. Untrusted page execution is separated from browser UI and privileged services.
2. Every supported production platform has a verified renderer sandbox; unsupported production launches fail closed.
3. Renderer IPC is bounded, context-validated, capability-scoped, and covered by negative security tests.
4. Startup, navigation, crash, cancellation, and shutdown behavior have automated regression coverage.
5. The ordinary GUI can use the validated renderer path without losing the required browser features.
6. The test matrix documents remaining standards and site-compatibility limitations.


## Completed browser-shell milestone — 1B: Multi-tab foundation

This browser-shell workstream ran alongside the remaining security-hardening work in Milestone 1A. The single-window multi-tab foundation is now complete. It does not introduce multiple native windows.

- [x] Define a stable tab identity and a per-tab state object. Each tab must own its browser session, renderer lifecycle, navigation history, address and title, layout/style state, input/scroll state, and HTML-video/audio state.
- [x] Keep the native window, display surface, shared UI resources, and tab collection at the window level. Do not create a native window or a complete GUI instance for every tab.
- [x] Add a tab collection with tested create, activate, and close operations, including active-tab selection when the current tab closes and a deliberate last-tab behavior.
- [x] Route rendering, keyboard/pointer/touch input, resize notifications, renderer polling, and media events only to the active tab. Preserve inactive tabs' page state when switching.
- [x] Add a tab strip and basic new-tab, close-tab, and switch-tab interactions. Add standard shortcuts for creating, closing, cycling, and selecting tabs.
- [x] Add regression tests for independent navigation histories, state preservation across switches, active-tab close behavior, and prevention of cross-tab input or renderer-event delivery.
- [ ] Design multi-window ownership at the application level, with each window managing its own tab collection. Deferred to a future milestone.

**Milestone 1B exit criteria:** multiple tabs can be created, activated, navigated, and closed in one window; switching tabs preserves each page's state; only the active tab receives foreground input and rendering work; and tab lifecycle tests pass. This does not imply persistent profiles, Ghost Mode, bookmarks, downloads, or production-ready site isolation.

**Completion record (December 24, 2026):** Delivered through PR #2, merged as
`8c30c41`. All five required GitHub checks passed, including iOS, macOS Intel,
macOS Apple Silicon, universal macOS packaging, and documentation.

**Next priority:** Resume Milestone 1A. Focus on native platform sandbox coverage,
renderer IPC authorization, lifecycle/reliability testing, and the security
acceptance criteria required before making isolated rendering the default.
