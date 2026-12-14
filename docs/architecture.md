# Independent browser-engine architecture

## Non-negotiable decision

Katz Browser will be an independent browser implementation. We will not embed, fork, wrap, or vendor an existing browser engine or JavaScript engine. In particular, no Chromium/Blink/V8, Firefox/Gecko/SpiderMonkey, Safari/WebKit/JavaScriptCore, CEF, Electron, Servo, Ladybird, or other browser-engine code will be used as the foundation.

The project will implement its own browser shell and web engine, following public specifications and writing original code. We can use carefully reviewed low-level libraries for commodity infrastructure—such as TLS/cryptographic primitives, font shaping, image/video codecs, GPU interfaces, compression, and OS integration—because reimplementing cryptography and every codec would add risk without making the browser engine more independent. Such dependencies must be declared in an SBOM, license-reviewed, security-reviewed, and pinned.

## Recommended implementation language

Use **Rust** for the engine and core services where practical. Its ownership and type systems can reduce classes of memory-safety bugs and make concurrency easier to reason about. This does not make the browser automatically secure: parsers, unsafe boundaries, GPU drivers, codecs, JIT compilation, IPC, and logic bugs still need rigorous review and isolation.

A native platform UI can use OS-native APIs or a non-browser UI toolkit. The browser's own web content must always be rendered by Katz's engine, never an embedded system WebView.

## Engine layers

```text
Katz Desktop Shell
  ├─ Window / tabs / navigation / downloads / settings
  ├─ Profile, Space, and Ghost-session manager
  ├─ Multi-account Space selector / routing
  └─ Compatibility and privacy UI
          │
Browser Process / Coordinator
  ├─ Navigation, origin model, site isolation, policy enforcement
  ├─ Network service, cache, cookies, storage coordinator
  ├─ Process manager, IPC validation, crash recovery
  └─ Compatibility diagnostics and per-site profile selection
          │
Renderer Process (isolated by site / origin policy)
  ├─ HTML tokenizer + tree builder
  ├─ DOM + Web IDL bindings + event model
  ├─ CSS parser + cascade + computed style
  ├─ Layout + fragmentation + hit testing
  ├─ Text shaping integration + paint + retained display list
  ├─ Raster workers + GPU compositor
  ├─ Katz JavaScript parser + bytecode VM + garbage collector
  └─ Web APIs (implemented incrementally against standards)
          │
Platform Services
  ├─ TLS / OS crypto APIs / certificate verification
  ├─ Fonts / codecs / GPU / accessibility / notifications
  └─ File system / key store / operating-system sandbox
```

## Workspace proposal

```text
crates/
  katz-shell/                 # Native application windows and browser chrome
  katz-browser/               # Browser lifecycle, tabs, navigation, profiles
  katz-profile/               # Persistent profiles, Spaces, context keys, profile lifecycle
  katz-session/               # Ghost sessions, ephemeral lifecycle, teardown coordination
  katz-engine/                 # Engine coordinator and public internal interfaces
  katz-html/                   # HTML tokenizer and tree construction
  katz-dom/                    # Nodes, events, mutation observers, ranges
  katz-webidl/                 # Binding generator/runtime for Web IDL interfaces
  katz-css-syntax/             # CSS tokenizer and parser
  katz-style/                  # Cascade, inheritance, computed styles
  katz-layout/                 # Formatting contexts, flex/grid, fragmentation
  katz-paint/                  # Display lists, hit testing, paint invalidation
  katz-compositor/             # Raster scheduling and GPU composition
  katz-script-lexer/           # ECMAScript lexical analysis
  katz-script-parser/          # ECMAScript parser and AST
  katz-script-vm/              # Original bytecode VM and interpreter
  katz-script-gc/              # Memory management / garbage collection
  katz-webapi/                 # Fetch, URL, timers, storage, workers, etc.
  katz-network/                # HTTP stack integration, Fetch, DNS, TLS boundary
  katz-storage/                # Cookies, cache, IndexedDB, local/session storage, context-enforced partitions
  katz-security/               # Sandboxing, IPC, permissions, certificates, CSP
  katz-privacy/                # Blocking, partitioning, GPC, fingerprint policy
  katz-compat/                 # Detection, diagnosis, patches, site profiles
  katz-media/                  # Media pipeline and codec integration
  katz-accessibility/          # Accessibility tree and platform adapters
  katz-platform/               # OS-specific services and packaging
  katz-update/                 # Signed updates and rollback protection

spec-tests/
  wpt/                         # Pinned Web Platform Tests checkout/submodule
  test262/                     # Pinned ECMAScript test suite checkout/submodule
  regressions/                 # Katz-specific web compatibility regression tests
  security/                    # Fuzz, sandbox, origin, IPC and permission tests
  performance/                 # Startup, page-load, JS, rendering and memory tests
```

This layout is a starting point. Keep modules independently testable and define narrow interfaces between the DOM, style, layout, scripting, network, and browser processes.

## JavaScript engine strategy

JavaScript is a necessary part of modern-web compatibility, not a feature to remove. The current ECMAScript standard is actively maintained. The security design, threat model, third-party script policy, process isolation requirements, and JIT release gates are specified in [the JavaScript security model](javascript-security.md); that document is normative for implementation decisions.

Build an original ECMAScript implementation. Start with a parser, interpreter, bytecode format, built-in objects, promises/microtasks, modules, and a garbage collector. Implement language features in conformance-tested increments. Do not embed V8, SpiderMonkey, JavaScriptCore, QuickJS, Boa, or another existing JavaScript engine if the goal is a wholly original runtime.

A baseline interpreter will be much slower than mature optimizing engines. Prioritize correctness and security first. Add profiling and a tiered optimizing compiler/JIT only after the VM, garbage collector, deoptimization rules, memory protection, and executable-memory policy are mature. Treat JIT code generation as a high-risk security boundary.

## Rendering and performance strategy

- Stream HTML parsing while network data arrives; avoid requiring the full document before building the DOM.
- Use incremental style recalculation and layout invalidation rather than relaying out the entire page for every mutation.
- Keep a retained display list and invalidate only affected regions where correctness allows.
- Parallelize independent parsing, image decoding, rasterization, and compositing work with bounded queues and back-pressure.
- Keep GPU work asynchronous and recover cleanly from device loss.
- Use efficient arenas/handles and explicit lifetime boundaries for DOM/layout data; profile before introducing complex caching.
- Start with a correct interpreter; optimize JavaScript in measured hot paths.
- Keep privacy filtering off critical rendering paths where possible and use indexed rule matching.
- Apply process and memory budgets to background tabs; suspend only when doing so will not corrupt active work.

## Security and process model

- Treat HTML, CSS, JavaScript, fonts, media, downloads, extensions, and network responses as hostile input.
- Keep browser chrome, profile secrets, credentials, update keys, and permission decisions outside renderer processes.
- Use site/origin isolation and a renderer process sandbox from the earliest executable milestone—not as a later hardening task.
- Use capability-oriented IPC: renderers receive only the narrowly scoped operations they need. Validate every message, origin, frame, profile, and navigation transition.
- Apply least privilege to file access, camera, microphone, location, notifications, clipboard, USB/Bluetooth, downloads, and external protocol handlers.
- Use memory-safe code by default; isolate unavoidable unsafe FFI and document each unsafe boundary.
- Use vetted TLS and cryptographic implementations. Never invent cryptographic protocols or roll our own cryptography.
- Maintain a rapid security update process, signed update manifests, rollback protection, reproducible builds, and dependency provenance.

## Profile, Space, and session identity model

Every navigation and every operation that can read or write browser-managed state must carry a validated browsing-context key. The key must not be optional:

```text
BrowsingContextKey {
  profile_id: ProfileId,
  space_id: SpaceId,             // default Space for ordinary tabs
  session_kind: Persistent | Ephemeral(GhostSessionId),
  top_level_site: SchemefulSite,
  origin: Origin,
}
```

The storage coordinator, network/authentication service, service-worker registry, permission manager, password/autofill manager, download manager, compatibility service, crash/restore system, and renderer process manager must validate the key. A missing, stale, or mismatched context must fail closed.

**Persistent Spaces** are independent account contexts within a profile. Separate all site state and relevant browser-managed credentials/permissions per Space. Renderer reuse and privileged IPC authorization must include `ProfileId`, `SpaceId`, and site/origin. An origin loaded in one Space must not share cookies, storage, workers, authentication caches, or capabilities with the same origin in another Space.

**Ghost sessions** are ephemeral roots with no persistent-profile write capability. All child contexts/Spaces are ephemeral. The storage service should use memory-backed state; encrypted temporary spill storage, if required, is keyed by a secret held only in volatile memory. No Ghost state may enter persistent history, autocomplete, sync, password vault, session restore, crash dumps, or ordinary telemetry. End-of-session teardown stops workers, revokes permissions, closes network jobs, destroys keys and in-memory stores, and purges temporary downloads/files. Crash startup cleanup removes stale encrypted spill files without restoring session tabs.

A Space separates Katz-managed browser state, not network/device identity. Spaces share the same public IP and broadly standardized browser fingerprint by default. Optional per-Space network routing requires a separate threat model. OS-backed passkeys may be shared by the operating system; document and test platform behavior rather than claiming unsupported isolation.

For combined use, Ghost is the parent lifetime and Spaces are children. Ending Ghost destroys all children. A promotion/export operation may copy explicitly selected user files or bookmarks, but never cookies, tokens, credentials, or full website storage.

See [Ghost Mode and Multi Mode](private-sessions-and-multi-mode.md) for product guarantees, lifecycle, UI, data matrix, and verification gates.

## Compatibility architecture

Compatibility is a first-class engine subsystem, not a second browser and not a remote handoff. The `katz-compat` service consumes signals from navigation, the HTML/CSS parsers, JavaScript runtime, Fetch/networking, media, permissions, and layout. It creates a diagnosis with evidence and offers a reversible, origin-scoped profile or workaround.

See [Compatibility detection and repair](compatibility-system.md) for the policy, detection pipeline, repair levels, user experience, and security rules.

## External standards and test dependencies

Public specifications and test suites are allowed and encouraged. We implement the standards ourselves; using WPT/Test262 test cases does not mean using another browser's implementation. Track exact upstream revisions and licenses for any vendored tests.

- WHATWG HTML / DOM / Fetch / URL / Encoding / Storage standards.
- CSS Working Group specifications.
- TC39 ECMAScript and ECMA-402.
- Web IDL and relevant W3C Web APIs.
- IETF HTTP, TLS, DNS, URI and security standards.
- Khronos WebGL and graphics specifications where supported.
- WAI-ARIA and platform accessibility APIs.

## Explicit non-dependencies

No hidden system WebView, browser engine subprocess, remote Chrome instance, browser-engine SDK, or “temporary” Chromium fallback. Compatibility means our engine adapts behavior at a controlled, site-specific layer; it never silently delegates the page to another browser engine.
