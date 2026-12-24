# Implementation status

**Snapshot date:** December 24, 2026
**Project stage:** Working native desktop prototype; not a public beta.

This document describes the implementation that exists in the repository today. It is separate from the intended product requirements in [product-spec.md](product-spec.md) and the future architecture in [architecture.md](architecture.md).

## Current implementation

| Area | Status | Notes |
|---|---|---|
| Native desktop shell | Implemented, early | The project builds and runs as a native desktop application. |
| Tabs and windows | Not implemented | The GUI owns one native window and one page session. There is no tab collection, tab strip, tab switching, or new-window workflow. |
| History | Basic transient navigation only | Back/Forward use an in-memory URL list capped at 256 entries; there is no persistent history view or manager. |
| Bookmarks | Not implemented | No bookmark model or management UI exists. |
| Downloads | Not implemented | No user-facing download manager exists. |
| Settings and browser commands | Not implemented | There is no settings/help UI, one-action browsing-data clearing, page zoom, or print workflow. |
| Renderer process host and document mode | Implemented, opt-in prototype | `--isolated-renderer` launches a dedicated document-renderer child process. The browser host fetches and transfers the initial document, checks the renderer identity handshake, and exchanges renderer frames, resource requests, navigation, and context-bound HTML-video PCM frames plus playback/status messages through bounded IPC. The normal GUI still defaults to the integrated in-process path. |
| Operating-system renderer sandbox | Initial Windows and Linux backends implemented; broader platform validation incomplete | Windows document-transfer launch uses a parent-created AppContainer and Job Object. Linux now launches through a dedicated user namespace. The parent validates its real/effective/saved UID and GID, rejects root identity and capabilities, and requires `no_new_privs` to be unset before launching. The launcher requires trusted root-owned `unshare` and `setpriv` binaries plus setuid-root `newuidmap` and `newgidmap` helpers and subordinate-ID delegation; missing or unusable facilities fail closed. It maps the browser host UID to namespace UID 0 and the first delegated subordinate-GID range to namespace GID 0, with `setgroups=allow`. `setpriv` changes the renderer's primary IDs to namespace root, clears all supplementary groups, drops inheritable, ambient, and bounding capabilities, locks `SECBIT_NOROOT`, and sets `no_new_privs` before executing Katz. The child verifies its UID/GID maps, empty group list, zero capability sets, securebits, and `no_new_privs` before its IPC hello. The namespace transition preserves the browser's host UID and renderer PID for parent-side lifecycle management. The launcher attaches an optional delegated cgroup and marks inherited descriptors 3 and above close-on-exec before the first exec; the child performs a second descriptor cleanup. It then applies `RLIMIT_AS` (2 GiB), `RLIMIT_NOFILE` (128), disabled core dumps, Landlock, and seccomp-BPF before document data is accepted. Landlock grants read-only access to `/usr` and, when present, `/etc/fonts`; ABI 6 and later also support abstract UNIX socket and signal scopes, while the Landlock TSYNC option is selected from ABI 8. Seccomp uses TSYNC and a targeted denylist for network socket APIs, process escape, executable launch, mount/namespace operations, selected kernel interfaces, and selected filesystem metadata mutations. `clone3` is rejected and `clone` is restricted to thread-style flags. This is not a complete syscall allowlist or a guarantee against every metadata mutation. Optional cgroup v2 controls are available when `KATZ_RENDERER_CGROUP_ROOT` points to an administrator-provisioned, empty delegated domain root with CPU and memory controllers enabled: each renderer receives a 2 GiB `memory.max` and a `cpu.max` quota equal to 80% of the reported available parallelism. Namespace-aware cgroup attachment and CPU/memory enforcement tests passed in WSL2 using temporary systemd delegation. `RLIMIT_AS` limits virtual address space, not resident memory. Native Linux distribution/kernel coverage remains outstanding. macOS, Android, and iOS backends are not implemented; unsupported isolated-renderer launches fail closed. |
| HTML | Partial | An original HTML parser and document tree are implemented. |
| DOM | Partial | Core document and tree operations exist; browser API coverage is incomplete. |
| CSS | Partial | CSS parsing and style resolution are implemented, but coverage is limited. |
| Layout and rendering | Partial | Katz has its own layout and rendering components. Standards coverage and rendering behavior remain incomplete. |
| JavaScript | Partial | An original Rust-based JavaScript runtime exists. It is not a complete ECMAScript or Web API implementation. |
| Networking | Partial | An original networking component exists. Full browser networking behavior and compatibility remain ongoing work. |
| Images and fonts | Partial | Image and font support exists, with format and behavior coverage still limited. |
| Video playback | Implemented, early | Inline HTML `<video>` supports a limited WebM/VP9 path in both renderer modes. In `--isolated-renderer`, the child discovers video elements, requests media bytes through the browser broker, and decodes both VP9 video and Opus audio. It sends bounded, context-bound interleaved f32 PCM frames to the parent for trusted audio-device output; the parent does not parse the media container or decode Opus on this path. An audio playback clock is sent to the child to schedule video frames. Play/Pause controls and seeking while paused or playing are supported. The automated `renderer_html_video` integration test runs under `cargo test --workspace` on WSL/Linux and native Windows, checking media transfer, frame progression, playback commands, seeks, and broker requests. Native Windows manual playback, pause/resume, and scrubbing checks also passed. The automated test uses a synthetic audio clock and does not verify physical audio-device output. This remains a limited WebM/VP9/Opus implementation, not general HTML media compatibility. |
| Matroska/WebM parser preflight | Implemented, initial guardrails | `katz-media` limits container input to 64 MiB and Symphonia demuxer-initialization reads to 1 MiB. Before demuxer construction, an 8 KiB buffered, header-only EBML scan (maximum 1,000,000 elements) rejects unknown-sized block elements and `SimpleBlock` or nested `Block` payloads over 16 MiB, seeking over payload data rather than buffering it. Existing post-demux packet checks remain; VP9 dimensions are limited to 8,192 per side and 16,777,216 pixels. These targeted limits are not a process-wide memory cap and do not account for all demuxer metadata, decoded frames, codec scratch, or other allocations. All 29 `katz-media` tests, including the preflight cases, and the full workspace test runs passed on WSL/Linux and native Windows. |
| WebM decoder fuzzing | Exploratory, initial | The standalone `fuzz/` workspace contains two libFuzzer targets and is excluded from the production workspace. `webm_decode` exercises VP9 and Opus decoding, with a maximum of eight decoded frames per codec per input. Its two bounded WSL runs completed 1,850 executions; the longer run reached 6,863 coverage points, 15,544 features and 383 MiB peak RSS. `webm_open` exercises decoder construction, EBML preflight, Symphonia initialization and track discovery without packet decoding. Its 120-second run completed 984,659 executions, reached 2,715 coverage points, 4,861 features and 445 MiB peak RSS. Both used valid WebM seeds and a 1 MiB maximum generated input. No crash, timeout, AddressSanitizer finding or crash artifact was observed. Subsequent inspection counted 85 full-decoding corpus files and 465 initialization corpus files. Both targets build successfully on WSL/Linux. Production parser tests and workspace tests passed on WSL/Linux and native Windows. This is preliminary fuzz evidence, not proof of parser safety. |
| Video seeking | Tested | Seeking while playing and paused is covered by the automated isolated-renderer IPC test on WSL/Linux and native Windows. Native Windows manual testing also confirmed scrubbing and resuming from the selected position. |
| Touch and gesture input | Automated coverage; physical device unverified | Host-side tests cover multi-touch suppression, OS cancellation, and content-drag cancellation without click. The isolated-renderer HTML-video IPC smoke test covers paused and playing timeline seeks plus cancellation and playback-state restoration; it passed on WSL/Linux and native Windows. No touchscreen device was detected in the native Windows test environment, so physical touchscreen input was not tested. |

## Security and isolation gaps

The current prototype must not be described as a hardened or secure browser.

The child-process work has advanced beyond a bootstrap-only smoke test: an opt-in document-renderer host can transfer a document and exchange frames, resource requests, and navigation messages with a child process.

However, this is not yet a complete production security boundary. The normal GUI still defaults to the integrated in-process renderer. Windows applies AppContainer restrictions during process creation. Linux now enters a dedicated user namespace before Katz starts: the launcher maps the browser's host UID to namespace UID 0 and maps the first delegated subordinate-GID range to namespace GID 0. With `setgroups=allow`, `setpriv` clears inherited supplementary groups, drops all capability sets, locks the no-root securebits, and sets `no_new_privs` before executing Katz. The browser's host UID and the renderer PID are preserved so the browser can still signal and reap the child. The launcher attaches an optional cgroup and marks inherited file descriptors 3 and above close-on-exec before the first exec; Katz performs a second descriptor cleanup, verifies the namespace maps and privilege state, applies resource limits, then installs Landlock and seccomp-BPF before its IPC hello and before page data is transferred. The namespace-specific descriptor/credential regression and all Linux renderer smoke paths passed in WSL2. This backend requires working user namespaces, trusted util-linux tools, setuid mapping helpers, and subordinate-ID delegation; unsupported configurations fail closed.

The Linux backend is an initial layered restriction, not a complete syscall allowlist or a production security boundary. Landlock limits filesystem access to read-only `/usr` and optionally `/etc/fonts`; seccomp denies selected network, process-escape, mount, kernel-interface, and metadata-mutation syscalls. Metadata reads (`stat`, `fstat`, and `access`) on permitted `/usr` were explicitly regression-tested. Not every filesystem metadata operation is blocked. The WSL2 environment reports Landlock ABI 7, so the ABI 8 Landlock TSYNC runtime path has not been exercised. Its `RLIMIT_AS` ceiling is a virtual-address-space limit, not a physical-memory ceiling. The optional cgroup v2 manager configures a per-renderer 2 GiB memory ceiling and CPU quota when supplied a validated, empty delegated domain root; the attachment and enforcement integration tests remain ignored in ordinary workspace runs because they require delegated cgroup v2. Both passed when explicitly executed inside a temporary delegated WSL2 systemd user service. The CPU test observed increases in `nr_throttled` and `throttled_usec`; the memory test observed a dedicated child receive `SIGKILL` and an increased `memory.events` `oom_kill` counter. Ordinary WSL shell sessions cannot write the hierarchy directly, but the temporary delegation provides a writable subtree. Native Linux distribution/kernel coverage and native ARM64 execution remain outstanding. macOS and mobile sandbox backends remain unavailable. Unsupported isolated-renderer launches fail closed. These initial backends do not establish a complete production security boundary.

The following target protections remain outstanding or incomplete:

- Production-default isolated renderer execution.
- Native Linux distribution/kernel validation and native ARM64 runtime validation. Live cgroup CPU/memory enforcement has been verified in WSL2 using temporary systemd delegation; native Linux resource-control validation remains outstanding.
- Verified operating-system sandboxing for every supported production platform, with fail-closed behavior.
- Complete site isolation and process-level origin separation.
- Capability-based inter-process communication.
- A complete browser coordinator and profile/session architecture.
- The full privacy modes and protections described in the product specification.

Until these protections exist and have been validated, the prototype should be used with that limitation clearly understood.

## Product areas not yet delivered to the target specification

The broader product requirements include features that are not yet implemented to their intended scope. These include tab and multi-window management, persistent history, bookmarks, downloads management, page zoom, printing, settings/help surfaces, one-action browsing-data deletion, profile management, privacy modes, permissions, compatibility diagnostics, and the planned site-repair workflow. Current Back/Forward history is only transient in-memory navigation state.

A feature should only be called complete when its implementation and relevant tests support that claim.

## Workspace

The current Cargo workspace contains these 17 crates:

- `katz-browser`
- `katz-broker`
- `katz-core`
- `katz-css`
- `katz-dom`
- `katz-gui`
- `katz-gui-android`
- `katz-gui-ios`
- `katz-html`
- `katz-image`
- `katz-ipc`
- `katz-js`
- `katz-layout`
- `katz-media`
- `katz-net`
- `katz-render`
- `katz-sandbox`

The existence of a crate does not imply that its planned platform or feature set is complete.

## Validation snapshot

The latest full workspace validation was completed on December 23, 2026. WSL/Linux passed `cargo fmt --all -- --check`, `git diff --check`, and `cargo test --workspace --quiet`, with 1,207 tests passed, four ignored, and no failures. The four ignored tests comprise three Linux sandbox integration tests requiring special namespace/cgroup setup and one Web Platform Test requiring an external fixture path. Native Windows passed `cargo fmt --all -- --check` and `cargo test --workspace --quiet`, with 1,201 tests passed, one ignored, and no failures. The Windows ignored test requires an external Web Platform Test fixture. The isolated HTML-video integration test passed on both platforms as part of their default workspace test runs. The namespace-aware descriptor/credential test was explicitly run and passed. Both delegated cgroup integration tests were also explicitly run successfully after the namespace launcher was integrated: child attachment and cleanup passed, CPU throttling counters increased under a 1% quota, and the 64 MiB memory test caused the dedicated child to receive `SIGKILL` while `memory.events` `oom_kill` increased. The Linux bootstrap, document-navigation, resource-broker, and persistent renderer-host smoke tests all passed with the namespace-aware launcher. The remaining workspace unit, integration, and documentation tests also passed. Windows GNU cross-compilation checks passed for `katz-gui` and `katz-sandbox`; four native Windows AppContainer integration tests passed in the December 23 workspace run. In native Windows testing, the renderer-host input stress smoke test passed five consecutive runs, each exercising 280 keyboard transitions, 24 pointer/wheel pairs, and 16 mouse-button pairs. The automated `scripts/windows-renderer-crash-recovery.ps1` regression also passed: it terminated the sole verified renderer child, confirmed the browser parent survived and displayed the recovery screen, verified that reload launched a replacement renderer, and confirmed normal browser shutdown left no renderer child. The script also handled a renderer PID change during the test by revalidating the sole direct child before termination.
A subsequent December 23, 2026 full-workspace rerun passed on both WSL/Linux and native Windows after the `katz-media` parser-hardening tests reached 23 cases. On both platforms, `cargo fmt --all -- --check` and `cargo test --workspace --quiet` exited successfully; `git diff --check` also passed on WSL. These later reruns are recorded by exit status rather than an aggregate test count.


Before the user-namespace launcher was integrated, a live WSL2 persistent-renderer-host run verified cgroup membership, a `memory.max` of `2147483648` (2 GiB), and `cpu.max` of `320000 100000` in a four-CPU test environment; 25 resource-broker IPC smoke runs also passed with no cgroup leaks. After namespace integration, the dedicated cgroup attachment and CPU/memory enforcement tests were rerun successfully through the new launcher, and no renderer cgroup directories remained after cleanup. The namespace-aware persistent renderer-host smoke test also passed without optional cgroup configuration.

AArch64 cross-compilation for `aarch64-unknown-linux-gnu` passed for both `katz-sandbox` and `katz-gui`. Both crates' test binaries also compiled successfully with `cargo test --no-run`. These are compile/link checks only; the ARM64 binaries have not been executed on native ARM64 Linux or an emulator.

A manual native Windows smoke test confirmed inline HTML-video playback, pause/resume, scrubbing, and resuming from a selected position after seeking while paused. The automated `crates/katz-gui/tests/renderer_html_video.rs` integration test now launches the isolated renderer through the GUI executable and runs as part of the normal workspace suite on WSL/Linux and native Windows. It verifies transfer of the 15,772-byte WebM fixture, five audio-clock-driven frame updates, Play/Pause commands, seeks while paused and playing, and broker requests. The test uses a synthetic audio clock and does not require an audio device.

These results demonstrate working prototype functionality. They do not establish full web-standards conformance, broad site compatibility, or completion of a security review.

## Compatibility probes

- **Local document-renderer probe:** manually checked in the opt-in child-process mode. Heading and paragraph text render, the input has a visible border, and a button click runs JavaScript and updates the page text. Paragraph spacing and form-control layout have dedicated regression tests.
- **YouTube:** an earlier probe discovered and executed 43 scripts with no reported script errors, but the visible page remained incomplete: only a three-dot shell appeared, without functioning search, buttons, or video results. This is an unresolved compatibility case, not a successful site-compatibility result. Script execution alone does not establish that an application works.

## Browser-shell priority — Milestone 1B

Introduce a real per-tab state model and tab lifecycle, initially within one native window. This is a separate product-shell workstream; it does not replace or relax the renderer-security requirements in Milestone 1A. Multi-window support should follow after tab ownership and lifecycle are stable.

## Continuing security-hardening work — Milestone 1A

**Milestone 1A — Isolated renderer hardening and integration.**

1. Extend platform validation: validate native Linux distributions and kernels; repeat cgroup v2 resource-control testing on native Linux; and implement additional production platform backends before supporting them. WSL2 delegated cgroup attachment, CPU throttling, memory OOM enforcement, live renderer-host limits, and resource IPC cleanup have been verified. Unsupported isolated-renderer launches must fail closed.
2. Expand Windows AppContainer launch, resource-policy, and process-lifecycle regression coverage across supported Windows versions; the current native crash-recovery and renderer-input stress regressions pass.
3. Finish context-validated, capability-scoped IPC and test malformed messages, stale contexts, navigation cancellation, timeouts, and renderer crashes.
4. Compare the in-process and child-renderer paths with repeatable tests for basic pages, forms, JavaScript events, CSS, navigation, images, and scrolling.
5. Expand the initial isolated HTML-video integration: broaden supported containers/codecs and media behavior, validate audio-device output and audio/video synchronization across more environments, and extend regression coverage for resource failures, cancellation, and navigation.
6. Make the isolated renderer the normal GUI path only when the production sandbox and feature requirements pass on the supported platforms.

YouTube remains a recurring compatibility benchmark alongside simpler pages. Diagnose missing standards features and fix the engine where possible; avoid accumulating YouTube-specific workarounds before the underlying platform capabilities are understood.

The prototype is not production-ready until the process boundary, sandbox, broker, site isolation, and security acceptance tests have been implemented and reviewed.

## Resource IPC lifecycle validation

The resource IPC lifecycle now has regression coverage for retiring requests
when a document context is committed or aborted, failing their callbacks,
sending context-bound cancellation messages, draining late responses, and
restoring the previous resource context after an aborted candidate. The broker
rejects non-increasing request IDs per renderer connection, including replay
after its bounded completed-request history has evicted an entry. Late
cancellation acknowledgements are idempotent only for a matching request and
document context. Cancellation also suppresses a network completion that was
already queued before the broker processed the cancellation. The current broker
suite has 31 passing tests and the browser suite has 72 passing library tests.
Explicit resource timeout policy and broader malformed-message/fuzz coverage
remain open work.
