# JavaScript security model

## Executive decision

JavaScript is required for broad modern-web compatibility. The language is not obsolete: ECMAScript is actively standardized, with ECMA-262 2026 published as the 17th edition in June 2026. The risk is not simply that JavaScript exists or is old. The risk comes from executing attacker-controlled code, bugs in the engine or Web APIs, unsafe privilege boundaries, and browser vulnerabilities that let an attacker escape containment.

Katz will implement its own ECMAScript runtime from public standards and original code. It will not embed V8, SpiderMonkey, JavaScriptCore, QuickJS, Boa, or another pre-existing JavaScript engine. The runtime must be treated as a high-risk component and designed under a hostile-input threat model from the first prototype.

## Understand the threat correctly

These threats are related but different:

1. **Malvertising:** a malicious or hijacked advertisement may run scripts, force redirects, open deceptive pages, fingerprint visitors, or deliver an exploit. A user may not need to click the ad for some campaigns to cause harm.
2. **Web application attacks:** hostile scripts may abuse the privileges the same-origin policy gives them within the site where they execute, exploit weak site code, steal session data accessible to that site, or trick a user into an action.
3. **Engine vulnerabilities:** a crafted JavaScript program may trigger a bug in parsing, bytecode execution, garbage collection, JIT compilation, or a Web API binding. A successful native-code exploit is not the normal result of simply running JavaScript, but engine bugs can make it possible.
4. **Sandbox escapes / privilege escalation:** if an attacker compromises a renderer, a second bug or overly powerful IPC interface may let them reach files, credentials, other sites, browser UI, or the operating system.
5. **Abusive Web APIs:** even without an engine exploit, a page may request permissions or use legitimate APIs in unwanted ways. These must be mediated by browser policy and user permission.

A JavaScript sandbox is not a substitute for OS-level process isolation. A renderer compromise must be assumed possible and contained.

## Runtime placement and privilege boundaries

- Execute all website JavaScript in untrusted renderer processes, never in the browser coordinator, profile manager, password manager, update service, or privileged browser UI process.
- Put cross-site documents and third-party frames behind site/origin process boundaries wherever the web compatibility model permits. Never rely on the same-origin policy as the only isolation boundary.
- The renderer must have no direct filesystem access, raw socket access, arbitrary process creation, access to profile secrets, or direct access to OS credentials.
- Route network, storage, downloads, permissions, clipboard, camera, microphone, location, notifications, USB/Bluetooth, and external-protocol operations through narrow browser-owned brokers.
- Every broker request must include and validate the browsing context: profile, Space, Ghost-session identifier if present, origin, frame, and operation. Missing or stale context fails closed.
- Use capability-oriented IPC with strict schemas, bounds checking, authorization at the privileged side, replay-resistant request lifetimes where appropriate, and fuzz coverage. Never trust a renderer's claimed origin or permissions.
- Keep browser chrome and privileged UI in separate processes/contexts from web content. A website must never be able to script Katz's settings, address bar, password vault, or permission UI.
- Enforce TLS certificate verification, the same-origin policy, CORS, CSP, sandbox attributes, mixed-content rules, and permission policy according to their standards. Compatibility mode must never silently weaken these core boundaries.

## Memory safety and implementation approach

- Implement the lexer, parser, bytecode VM, garbage collector, and Web IDL bindings primarily in Rust or another memory-safe language approved by the project.
- Keep `unsafe` code small, documented, reviewed, and covered by targeted tests. Use safe handles/indices for references crossing GC, DOM, or IPC boundaries rather than exposing raw pointers.
- Fuzz the lexer, parser, bytecode verifier, interpreter, garbage collector, structured clone, Web IDL bindings, and every native boundary with coverage-guided and grammar-aware fuzzers.
- Add property tests for GC invariants, object lifetime, bounds, exception unwinding, promise/microtask ordering, and cross-realm access.
- Run sanitizers and memory instrumentation in CI where supported. Differentially test language semantics against Test262 and standards behavior, without copying another engine implementation.
- Keep the runtime and Web APIs separate: a safe core language VM does not make an unsafe DOM binding or privileged Web API safe.

## JIT policy: security first, performance measured

### Initial releases

- Start with an interpreter and a verified bytecode format. Do not ship a JIT in the first executable milestones.
- The interpreter is not automatically secure; it still parses hostile input and needs memory-safe implementation, fuzzing, process sandboxing, and strict API mediation.
- Publish the performance cost honestly. A no-JIT runtime will initially lag mature optimizing engines on JavaScript-heavy workloads.

### Later JIT, only after a security review

A tiered JIT may be introduced only after the interpreter, garbage collector, deoptimization, type guards, executable-memory policy, and sandbox boundary are mature and independently reviewed. Requirements include:

- Strict W^X policy: memory must never be writable and executable at the same time; use platform-supported controlled transitions and enforce them in the OS sandbox.
- No renderer-controlled ability to request arbitrary executable mappings or load native modules.
- Harden code generation, relocation, inline caches, speculative optimization, deoptimization, and generated-code lifetime; fuzz and test these as attack surfaces.
- Keep generated code, code caches, and metadata scoped to the correct process/profile/session and discard them safely on teardown or engine update.
- Provide a user-selectable **Hardened Script Mode** that disables JIT and uses the interpreter, with a clear performance warning. Do not imply that disabling JIT removes all JavaScript risk.
- Maintain a rapid kill switch for disabling a JIT tier or optimization in a security emergency.

## Advertising and third-party script defenses

Katz should assume ad content and third-party scripts are untrusted.

### Default protections

- Ship Katz Shield with maintained, provenance-tracked network lists for known ads, trackers, malware delivery, phishing, and deceptive redirects.
- Block known malicious/ad resources before execution. Apply cosmetic filtering only as a separate presentation layer; hiding an ad visually is not equivalent to preventing its script/network request.
- Sandbox cross-origin embedded ad frames with the narrowest capability set compatible with normal browsing. Deny top-level navigation, popups, downloads, forms, storage, and permissions unless a specific safe behavior is deliberately granted. Opaque-origin sandboxing should be used where compatible.
- Apply per-site and per-Space storage partitioning and block third-party tracking state by default.
- Block unsolicited popups, automatic downloads, notification prompts, and navigation attempts without appropriate user activation.
- Keep blocklists updateable, signed, auditable, and reversible. A filter-list false positive should have a visible site-scoped exception with an expiry option.

### Important limitation: third-party script tags

A third-party script loaded directly into a page with a normal `<script src="...">` element generally executes with the embedding page's privileges, not as a separate origin. Merely putting cross-origin iframes in separate processes does not isolate those included scripts. Katz must therefore block known advertising/tracking script requests at the network/content-filter layer and expose a stricter per-site third-party-script policy. Do not claim that process isolation alone neutralizes every ad script.

### User-facing script controls

- **Balanced (default):** allow the first-party JavaScript required by sites, block known ads/trackers/malicious resources, sandbox third-party frames, and mediate powerful APIs.
- **Strict Script Mode:** block or ask before executing third-party scripts and apply stronger cross-site restrictions. Explain that some sites may break; offer a per-site temporary exception.
- **No JavaScript for this site:** an explicit site-level kill switch for users who prefer static content. This is not the default and is not a substitute for engine security.
- Show a compact indicator when Katz blocked a script or isolated an embedded frame. Let users inspect the reason without exposing page content to Katz servers.

Do not inject a browser-wide restrictive CSP into every site without a compatibility review; that can break legitimate applications and is not a replacement for network filtering and process isolation. Enforce each site's own CSP correctly and never bypass it for compatibility.

## Other active content

- Treat WebAssembly as hostile executable input too. Do not enable it until the process, memory, and API isolation model is tested; apply resource limits and the same origin/capability boundaries.
- Treat Web Workers and Service Workers as active code. Scope them to the owning origin, Space, and session; revoke/terminate them during Ghost teardown or Space deletion.
- Treat images, fonts, SVG, audio/video, PDF, archives, and codecs as hostile parser input even when they are not JavaScript. Keep decoders isolated where practical and use reviewed libraries.

## Privacy modes interaction

- Ghost Mode does not make JavaScript safe by itself. It isolates and removes Katz-managed local session state; scripts still execute under the same renderer sandbox and content-filter policy.
- Multi Mode must include Space identity in JS realms, workers, process selection, storage, service-worker registration, caches, permissions, and broker IPC. The same origin open in two Spaces must not share authentication or mutable browser state.
- Compatibility adapters must be declarative or narrowly reviewed. Never download or execute arbitrary compatibility JavaScript with browser-process privileges. Site adapters run only in the target site's renderer context and cannot widen browser capabilities.

## Verification and release gates

- Run Test262 continuously and publish results by feature category; a pass percentage alone is not a security guarantee.
- Fuzz the language runtime, parser, GC, Web IDL, DOM bindings, CSP, workers, structured clone, and IPC.
- Add malicious-ad fixtures: script redirect, hidden iframe, popup, auto-download, notification abuse, tracker script, malicious third-party script tag, and sandboxed-frame escape attempts.
- Test that renderer compromise does not grant filesystem access, access to another site/Space, password-vault access, arbitrary sockets, or browser UI control.
- Test W^X and sandbox policies on each supported OS before shipping any JIT.
- Test Ghost and Multi boundaries with scripts attempting to read cross-profile or cross-Space state.
- Require threat-model review for each new Web API, native dependency, JIT optimization, compatibility adapter type, and permission surface.
- Maintain a security update channel and publish supported engine revisions and vulnerability fixes promptly.

## User-facing promise

Katz cannot promise that JavaScript or advertisements are risk-free. It can promise a layered design: known harmful resources blocked, untrusted code confined to low-privilege renderer processes, browser capabilities mediated, site state isolated, vulnerabilities fuzzed and fixed, and privacy controls made understandable. Never market Ghost Mode, JIT-off mode, or ad blocking as guaranteed malware immunity.
