# Independent browser-engine architecture

## Non-negotiable decision

Katz Browser will be an independent browser implementation. We will not embed, fork, wrap, or vendor an existing browser engine or JavaScript engine. In particular, no Chromium/Blink/V8, Firefox/Gecko/SpiderMonkey, Safari/WebKit/JavaScriptCore, CEF, Electron, Servo, Ladybird, or other browser-engine code will be used as the foundation.

The project will implement its own browser shell and web engine, following public specifications and writing original code. We can use carefully reviewed low-level libraries for commodity infrastructure—such as TLS/cryptographic primitives, font shaping, image/video codecs, GPU interfaces, compression, and OS integration—because reimplementing cryptography and every codec would add risk without making the browser engine more independent. Such dependencies must be declared in an SBOM, license-reviewed, security-reviewed, and pinned.

## Recommended implementation language

Use **Rust** for the engine and core services where practical. Its ownership and type systems can reduce classes of memory-safety bugs and make concurrency easier to reason about. This does not make the browser automatically secure: parsers, unsafe boundaries, GPU drivers, codecs, JIT compilation, IPC, and logic bugs still need rigorous review and isolation.

A native platform UI can use OS-native APIs or a non-browser UI toolkit. The browser's own web content must always be rendered by Katz's engine, never an embedded system WebView.

## Current implementation versus target architecture

The architecture described below is the intended target design. It does not describe the current runtime process boundaries.

The current Cargo workspace contains 17 crates: katz-browser, katz-broker, katz-core, katz-css, katz-dom, katz-gui, katz-gui-android, katz-gui-ios, katz-html, katz-image, katz-ipc, katz-js, katz-layout, katz-media, katz-net, katz-render, and katz-sandbox.

The default desktop launch still integrates browser UI, page lifecycle, rendering, and JavaScript execution in the prototype process. An opt-in `--isolated-renderer` mode launches a dedicated document-renderer child process and uses bounded IPC for document transfer, frames, resource requests, navigation, and context-bound HTML-video PCM frames plus playback/status messages. The normal GUI has not yet switched to this child-renderer path. The current shell owns one native window and one page session; tab and multi-window management are not implemented.

The Windows document-transfer launch path uses parent-created AppContainer restrictions and a Job Object. The automated native Windows crash-recovery regression has also passed: after the sole verified renderer child is terminated, the browser remains alive, presents its recovery screen, launches a replacement renderer after reload, and exits cleanly with no renderer child left behind. The renderer-host input stress smoke test passed five consecutive native Windows runs.

The opt-in isolated renderer also has an initial HTML-video pipeline. The child discovers HTML video elements and requests their media through the parent-side resource broker; VP9 frames and Opus audio are decoded in the child, which sends bounded, context-bound interleaved f32 PCM frames to the browser host for trusted audio-device output. The host sends an audio playback clock to the child for video-frame scheduling. The parent validates and queues PCM frames in order with playback and status events; the isolated-path audio backend resamples and outputs the PCM without parsing WebM or decoding Opus. The automated `crates/katz-gui/tests/renderer_html_video.rs` integration test runs as part of the default workspace suite on WSL/Linux and native Windows. It checks media transfer, audio-clock-driven frame progression, Play/Pause commands, seeking while paused and playing, and broker requests. It uses a synthetic audio clock and does not validate physical audio-device output. Native Windows manual playback, pause/resume, and scrubbing checks also passed.

The Matroska/WebM loader applies a 64 MiB input ceiling and limits source bytes read during Symphonia demuxer initialization to 1 MiB. Before demuxer construction, an 8 KiB buffered, header-only EBML preflight scans at most 1,000,000 elements. It rejects unknown-sized block elements and `SimpleBlock` or nested `Block` payloads larger than 16 MiB before Symphonia allocates those block bodies; it seeks over payloads and restores the source position to the beginning. Post-demux packet checks remain in place, and VP9 dimensions are limited to 8,192 per side and 16,777,216 pixels. These are targeted parser and media limits, not a process-wide memory bound: demuxer metadata, decoded frames, codec scratch space, and other allocations are not all covered.
A separate `fuzz/` package provides two `cargo-fuzz`/libFuzzer targets. `webm_decode` exercises the VP9 and Opus decoder paths, sharing each input buffer and processing at most eight decoded frames per codec per input. Two bounded WSL sessions (60 and 120 seconds, 1 MiB maximum generated input) completed 1,850 executions; the longer session reached 6,863 coverage points and 15,544 features with 383 MiB peak RSS. The `webm_open` target exercises decoder construction, EBML preflight, Symphonia demuxer initialization and track discovery without decoding packets. Its 120-second WSL session completed 984,659 executions, reached 2,715 coverage points and 4,861 features, and reported 445 MiB peak RSS. Both targets completed without observed crashes, timeouts or AddressSanitizer findings. Subsequent inspection found 85 files in the full-decoding corpus, 465 in the initialization corpus, and no crash artifacts. These results are preliminary exploratory fuzzing, not comprehensive parser or security validation.


The Linux renderer launcher validates that the browser has matching non-root real/effective/saved UIDs and GIDs, no active/permitted/inheritable capabilities, and `no_new_privs` unset. It resolves trusted root-owned, non-group/world-writable `unshare`, `setpriv`, `newuidmap`, and `newgidmap` tools; the mapping helpers must be setuid-root. The launcher creates a user namespace mapping the browser host UID to namespace UID 0 and the first delegated subordinate-GID range to namespace GID 0, with `setgroups=allow`. `setpriv` clears supplementary groups, sets the renderer's primary IDs to namespace root, drops inheritable/ambient/bounding capabilities, locks `SECBIT_NOROOT`, and sets `no_new_privs` before executing Katz. The child verifies the exact UID map, a single subordinate GID mapping that excludes the browser's primary host GID, `setgroups=allow`, an empty supplementary-group list, zero capability sets, locked no-root securebits, and `NoNewPrivs: 1` before sending its IPC hello. The browser's host UID and child PID are preserved. In the launcher's pre-exec hook, an optional cgroup attachment happens before namespace setup and inherited descriptors numbered 3 and above are marked close-on-exec; the kernel closes them on successful exec before the dynamic loader starts. The child performs a second descriptor cleanup, applies resource limits (`RLIMIT_AS` 2 GiB, `RLIMIT_NOFILE` 128, and disabled core dumps), then installs Landlock and seccomp-BPF before sending the IPC hello or receiving document data. These child restrictions are not installed by the parent at process creation.

Landlock grants read-only access to `/usr` and, when present, `/etc/fonts`. On kernels with Landlock ABI 6 or later, the ruleset also scopes abstract UNIX sockets and signal delivery. The `LANDLOCK_RESTRICT_SELF_TSYNC` option is selected on ABI 8 or later; the single-threaded-process guard remains necessary on earlier ABIs. Seccomp uses thread synchronization and a targeted syscall denylist covering network socket APIs, process escape and executable-launch interfaces, mount and namespace operations, selected kernel interfaces, and selected filesystem metadata mutations. Thread creation is restricted to expected thread-style clone flags, while `clone3` is rejected. This is not a complete syscall allowlist, and it does not prevent every possible filesystem metadata change. The namespace bootstrap now clears all inherited supplementary groups before Katz starts, and the child verifies that `getgroups()` returns an empty list. The launcher deliberately maps only the first delegated subordinate-GID range; the browser's primary host GID must not be included in that range.

The WSL2 validation environment reports Landlock ABI 7. Ordinary shell sessions cannot write the cgroup hierarchy, but a temporary systemd user service with `Delegate=cpu memory` and `DelegateSubgroup=probe-host` provides a writable delegated subtree for renderer cgroup testing. The optional cgroup v2 manager accepts only a validated, empty delegated domain root with CPU and memory controllers enabled; it creates a per-renderer cgroup with a 2 GiB `memory.max` and a `cpu.max` quota equal to 80% of reported available parallelism, attaching the child before namespace setup and exec. The attachment and enforcement integration tests remain intentionally ignored in default workspace runs because they require a delegated cgroup v2 root; both were explicitly rerun successfully through the namespace-aware launcher inside temporary WSL2 systemd user-service delegation. The attachment test verified child placement and cleanup; the enforcement test observed CPU throttling counters and memory OOM enforcement. `RLIMIT_AS` limits virtual address space rather than resident memory. The latest WSL2 Linux sandbox suite has 18 passing tests and three intentionally ignored integration tests. The namespace-aware descriptor/credential test was explicitly run and passed; both cgroup integration tests were also explicitly run and passed after the namespace change. The December 23, 2026 full WSL/Linux workspace run passed with 1,207 tests passed, four ignored, and no failures. The four ignored tests comprise the three Linux sandbox integration tests requiring special namespace/cgroup setup and one external-fixture Web Platform Test. The native Windows workspace run passed with 1,201 tests passed, one ignored, and no failures; its ignored test requires an external Web Platform Test fixture. The isolated HTML-video integration test passed in both default workspace runs, and four native Windows AppContainer integration tests passed. The Linux bootstrap, document-navigation, resource-broker, and persistent renderer-host smoke tests all passed after namespace integration. Earlier WSL2 live-host testing verified the cgroup manager's 2 GiB memory ceiling and CPU quota, and 25 resource-broker IPC runs completed without cgroup leaks before the namespace update. The sandbox and GUI cross-compile for `aarch64-unknown-linux-gnu`, and their test binaries compile with `--no-run`; these are compile/link checks, not ARM64 runtime validation. Native Linux distribution/kernel coverage and native ARM64 execution remain outstanding. macOS, Android, and iOS sandbox backends are not implemented, and unsupported isolated-renderer launches fail closed.

A complete browser coordinator, verified sandbox support on every production platform, fully capability-constrained IPC, site/origin isolation, and the profile/session manager remain incomplete implementation work.

## Target engine layers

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

## Target workspace decomposition (future)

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

## Resource-request lifecycle

Resource requests are scoped to browser-issued document-context identifiers on
each renderer connection. Committing a new document retires requests belonging
to the previous context; aborting a provisional navigation retires requests
belonging to that candidate. The renderer-side loader fails the retired
callbacks, sends context-bound cancellation messages, and retains request
tombstones so late response data can be drained without being delivered to the
new document.

The broker enforces strictly increasing request IDs per renderer connection
and rejects reused or replayed IDs. It retains a bounded history of the 64 most
recently completed requests so a late cancellation can be acknowledged
idempotently only when its document context matches. Cancellation marks a
pending request cancelled even when its network completion is already queued,
preventing that completion from being delivered as a response. These paths have
regression coverage for navigation commit, candidate abort, late responses,
late cancellation acknowledgements, context mismatch, replay, and queued
completion suppression. Explicit resource timeout policy remains outstanding.
