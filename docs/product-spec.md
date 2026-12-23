# Product requirements

> **Implementation status:** This document describes the intended Katz Browser product and its long-term requirements. It does not claim that every listed feature is currently implemented. Katz Browser is presently an executable native desktop prototype. For the actual implementation inventory, see [implementation status](implementation-status.md). For development priorities, see the [roadmap](roadmap.md).

## Vision

Katz Browser is an independent, privacy-first, high-performance browser with its own rendering and JavaScript engines. It should make the modern web work without relying on Chromium, Firefox, WebKit, or a system WebView. When a site breaks, Katz should diagnose and repair the issue inside Katz whenever safely possible.

## Target user

People who want strong privacy and a capable everyday browser, and who value an open, independent browser engine rather than another branded wrapper around an existing engine.

## Core product requirements

### Independent engine

- Original browser shell and original browser engine.
- No Chromium/Blink/V8, Gecko/SpiderMonkey, WebKit/JavaScriptCore, CEF, Electron, Servo, Ladybird, or system WebView as a rendering or scripting foundation.
- Original HTML parser/tree builder, DOM, CSS parser/style engine, layout, paint/compositor, JavaScript runtime, and Web API implementation.
- Public standards, conformance suites, low-level OS interfaces, audited crypto/TLS, font, codec, and graphics libraries are permitted subject to dependency review.
- Do not write cryptographic primitives or protocols from scratch.

### Browser shell

- Windows, tabs, navigation, address/search bar, downloads, bookmarks, history, find-in-page, profiles, settings, and permissions.
- Native app UI; web content is rendered only by Katz's own engine.
- Clear engine version and compatibility state in diagnostics.

## Privacy modes

### Balanced (default)

- Block known ad, tracking, and malicious domains/requests using maintained lists.
- Partition third-party cookies, cache, storage, and other testable browser state by top-level site.
- Strip known tracking query parameters from navigation URLs, retaining per-site exceptions.
- Send Global Privacy Control where applicable.
- Apply low-breakage fingerprint defenses based on signal reduction and standardization.
- Limit WebRTC exposure to local/private addresses by default; clearly disclose effect on calling apps.
- Do not send history, search terms, page URLs, or unique advertising identifiers to Katz services.

### Hardened

- Stronger content filtering and stricter third-party storage rules.
- Strict Script Mode to block or ask before third-party scripts execute, with temporary per-site exceptions.
- Optional interpreter-only execution (JIT disabled once a JIT exists), with a clear performance warning.
- More aggressive fingerprint-signal standardization, reduced API exposure, and screen letterboxing.
- Optional ephemeral site data.
- Prominent per-site compatibility override with automatic expiry option.
- Explain that resistance can make sites behave differently and does not make the user anonymous.

### Ghost Mode (True Incognito)

- Create a distinct ephemeral session with a hard storage-service boundary: no browsing/session data may be written to a persistent Katz profile.
- Keep cookies, cache, local/session storage, IndexedDB, CacheStorage, service workers, permissions, authentication state, temporary bookmarks, and download metadata session-only.
- Never save passwords typed in Ghost Mode; do not read normal-profile password/autofill data by default; disable history, autocomplete learning, sync, crash restore, and automatic diagnostics.
- Store downloads in a temporary location and purge them at session end. A user must explicitly choose “Save outside Ghost Mode” to persist a file. Apply the same explicit-export rule to bookmarks and reports.
- Prefer RAM-backed storage. If encrypted temporary spill storage is needed, use a per-session key held only in volatile memory and disclose OS swap/hibernation/crash-dump limitations.
- Disable automatic crash dumps and persistent logs for private contexts; no automatic recovery of private tabs after crash.
- Display a clear notice that Katz does not persist the session to its profile, but websites, signed-in accounts, network operators, the OS, and other local software may still record activity. Never label Ghost Mode anonymous or forensically untraceable.
- Ghost Mode may contain temporary Multi Mode Spaces; all child state is destroyed when the parent Ghost session ends.

### Multi Mode (Spaces)

- Allow multiple independent Spaces inside one browser profile/window, with distinct names, colors/icons, and optional per-site routing rules.
- Support simultaneous logins to the same origin (for example, multiple YouTube/Google, email, or social accounts) in different Spaces.
- Isolate cookies, local/session storage, IndexedDB, CacheStorage, service workers, shared workers, BroadcastChannel, Web Locks, HTTP/auth caches, permissions, credentials/autofill, downloads, push subscriptions, session restore, and Katz Compatibility settings by Space.
- Key renderer/process reuse and privileged IPC authorization by profile + Space + site/origin; prevent cross-Space access.
- Provide “Open Link in Space,” “Open Site in New Space,” and explicit tab-move behavior. Moving a tab does not copy authentication state; explain that the destination uses its own login.
- Spaces may be persistent or clear-on-exit. Deleting a Space removes all Katz-managed state belonging to it.
- Use standardized fingerprinting behavior across Spaces by default. Explain that Spaces separate browser state, not IP address, device identity, or website-side account records. Per-Space proxy support is a separately reviewed later feature.
- Treat OS-backed passkeys as a platform-specific boundary: do not claim per-Space separation unless verified on that platform.

### Combined Ghost + Multi behavior

- Ghost sessions can contain temporary Spaces; all child Spaces are ephemeral and are destroyed with the parent session.
- No Ghost Space can access normal-profile or persistent-Space cookies, storage, credentials, downloads, or permissions.
- Moving data out of Ghost requires an explicit, itemized export. Never export cookies, tokens, or complete website storage.

## Compatibility requirements

- Diagnose common breakage locally: browser identity blocks, missing APIs, JS exceptions, CSS feature gaps, failed resources, storage restrictions, media decode failures, and permission issues.
- Show evidence and confidence; never state “Chrome required” solely from a UA check without evidence.
- Offer a site-specific Chrome-compatible profile that changes selected compatibility surfaces in Katz. It must not hand the page to Chrome or import Chrome's engine.
- Offer safe polyfills/adapters, CSS/DOM web-compat quirks, site-specific identity presentation, permission guidance, and storage exceptions where justified.
- Fix underlying standards gaps in the engine where possible; don't accumulate permanent workarounds for standards bugs.
- Every workaround must be reversible, origin-scoped, visible, versioned, and covered by regression tests.
- Never disable TLS verification, the sandbox, same-origin policy, CSP, or core security controls to make a site work.
- No global UA spoofing or automatic global privacy downgrades.

## Performance requirements

- Measure Speedometer, JetStream/JS workloads, MotionMark/rendering, startup, navigation, memory, power, and background-tab behavior.
- Compare against public competing browsers on identical hardware and publish the exact versions and test protocol. Competitor comparison is measurement only; no competitor engine may be used in the product.
- Report engine-only and full-browser results separately where meaningful.
- Optimize parsing, layout, paint, compositing, JavaScript, networking, and tab memory based on profiles.
- Avoid claiming performance parity with mature engines until repeatable measurements show it.

## Security requirements

- Site/origin isolation and renderer sandbox from the first executable prototype.
- Execute website JavaScript only in low-privilege renderer processes; no direct renderer filesystem, raw socket, process, profile-secret, or browser-UI access.
- Broker and validate every privileged Web API operation using profile + Space + session + origin context.
- Block known advertising, tracking, malware-delivery, and deceptive-redirect resources by default; sandbox embedded third-party frames and provide a per-site Strict Script Mode.
- Treat third-party script tags as executing with the embedding page's privileges; process isolation of cross-origin iframes is not sufficient by itself.
- Start with an original, memory-safe interpreter and no JIT. Add JIT only after a dedicated threat-model review, W^X enforcement, fuzzing, and independent security review.
- See [JavaScript security model](javascript-security.md) for detailed requirements and release gates.
- Browser chrome and privileged UI separated from untrusted page content.
- Least-privilege capability-based IPC and strict origin/profile checks.
- Memory-safe code by default; narrow documented unsafe boundaries.
- Signed installers and updates, rollback protection, reproducible builds, SBOM, and timely security releases.
- Vetted TLS/crypto libraries; no home-grown cryptography.

## Non-functional privacy requirements

- No history or URL telemetry by default.
- Crash reporting, if added, must be opt-in, scrubbed, and accompanied by a preview of included diagnostics.
- No advertising profile, cross-site identity graph, or monetized browsing data.
- Privacy controls apply to normal windows, not only private mode.
- Publish filter-list provenance, update cadence, and rule exception behavior.

## Explicit non-goals for the first public beta

- Full standards coverage on day one; ship support in measured, clearly documented increments.
- Full Chrome API/behavior emulation.
- Claiming Tor-level anonymity on a direct connection.
- AI page summarization, account-based cloud sync, rewards, cryptocurrency wallets, or ad monetization.
- A large extension catalogue before the permission and sandbox model is reviewed.
- Any silent fallback to another browser engine or remote browser.

## Acceptance criteria for a public beta

1. The browser renders and scripts pages using only Katz's original engine.
2. Signed, reproducible installers for the selected supported desktop OS(s).
3. No critical or high severity unresolved security issue in the release candidate.
4. Published WPT/Test262 coverage and a transparent known-limitations list.
5. Privacy regression suite passes required state-partitioning tests and reaches the agreed tracker/fingerprinting targets on the named build.
6. No silent background analytics or unique user tracking identifiers.
7. Public performance results with hardware, OS, engine revision, test protocol, median, and variance.
8. Compatibility diagnostics and at least a minimal reversible per-site repair/profile system.
9. No known workaround bypasses certificate verification, sandboxing, same-origin policy, or other core security controls.
10. Ghost Mode passes storage-write boundary and teardown tests.
11. Multi Mode passes same-origin multi-account and cross-Space isolation tests.
