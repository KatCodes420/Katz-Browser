# ADR-0002: Isolate web content in sandboxed renderer processes

- Status: Accepted; an opt-in renderer-process prototype and initial Windows/Linux sandbox backends are implemented; production enforcement remains incomplete.
- Date: 2026-12-19
- Scope: Phase 1 secure application and engine architecture.

## Context

The current prototype integrates browser UI, navigation, networking, the DOM,
and JavaScript execution in one application process.

In particular:

- `KatzBrowserSession` owns the engine, network loader, DOM runtime, resource
  caches, and asynchronous resource-completion channels.
- The GUI directly accesses `KatzBrowserSession` and its DOM runtime.
- Navigation clones `KatzNetworkLoader` into an `Rc<dyn ScriptResourceLoader>`
  and injects it into the page runtime.
- `KatzDomRuntime` registers `document` and `navigator` host objects.
- JavaScript can invoke Rust functionality through native callbacks and
  host-object bindings.

This arrangement is useful for the prototype but does not isolate hostile
web content. Rust memory safety does not replace an operating-system process
boundary.

The existing security documents already require renderer isolation,
capability-based IPC, profile/Space/session identity, and fail-closed storage
authorization. This ADR makes those requirements an explicit architecture
decision.

## Decision

### 1. Separate browser and renderer processes

Use two distinct privilege domains.

**Browser process owns:**

- Native browser UI, windows, tabs, and navigation coordination.
- Renderer process creation, termination, and assignment.
- Authoritative browsing-context identity and navigation state.
- Network loading, TLS verification, cookie jars, and authentication state.
- Storage coordination and persistent profile access.
- Permission decisions, credentials, downloads, and external integrations.
- Browser settings, profile secrets, and privileged diagnostics.

**Renderer process owns:**

- HTML parsing and document construction.
- DOM state, JavaScript execution, and event dispatch.
- CSS style resolution, layout, and page rendering.
- Page-scoped resource state and rendering work.

Website JavaScript, HTML parsing, and other hostile content processing must not
execute in the privileged browser process.

The browser UI must never share a JavaScript execution context with website
content.

Image, font, media, and other complex decoders remain hostile-input attack
surfaces. Their placement and any additional utility-process separation must
be reviewed rather than assumed safe.

### 2. Use the existing browsing-context identity

Reuse the canonical identity model already defined in `architecture.md`:

`BrowsingContextKey = (ProfileId, SpaceId, SessionKind, TopLevelSite, Origin)`

A normal tab receives an explicit default `SpaceId`. Space identity must not
be optional after context creation.

`SessionKind` is either persistent or ephemeral. An ephemeral context carries
its unique `GhostSessionId`. All child contexts of a Ghost session remain
ephemeral.

The browser process is authoritative for this identity. A renderer cannot
choose its own profile, Space, session type, top-level site, or origin.

Every frame and document also receives browser-generated identity, including:

- A renderer process identity.
- A frame identity.
- A document identity.
- A navigation generation.

These identities allow the broker to reject requests belonging to old
documents, destroyed frames, or replaced navigations.

Missing, stale, or mismatched context must fail closed.

### 3. Renderer process reuse and isolation

The initial process policy is origin-keyed and context-partitioned.

A renderer may be reused only when its complete browsing-context key and
security/isolation requirements match.

In particular:

- Never reuse a renderer across profiles.
- Never reuse a renderer across Spaces.
- Never reuse a renderer between persistent and ephemeral sessions.
- Never reuse a renderer across different top-level site partitions.
- Never place different origins in the same renderer under the initial
  strict origin-isolation policy.
- Treat opaque origins as unique identities, not as one shared `"null"` origin.

Cross-origin frames receive separate renderer assignments. Same-origin frames
may share a renderer only when their complete context and isolation policy
allow it.

Process reuse is an optimization, never an authorization mechanism.

### 4. Capability-based IPC

All renderer-to-browser privileged operations must cross a narrow, typed IPC
interface.

The browser associates each IPC channel with the renderer process it
created. It maintains the authoritative mapping from that process to its
documents, frames, navigation generations, and browsing contexts.

Messages must contain a protocol version, request identifier, operation type,
and the relevant browser-issued document/frame routing identity.

The broker must validate routing identity against its own records. A context
identity or origin supplied in a message is not proof of authority.

The protocol must provide:

- Strict typed message schemas and versioning.
- Explicit maximum message and payload sizes.
- Bounded queues, request rates, and concurrent operations.
- Request cancellation and defined timeout behavior.
- Validation of enum values, lengths, and all untrusted fields.
- Rejection of unknown operations and malformed messages.
- Revocation of capabilities on navigation, frame destruction, and process
  termination.
- Fuzz testing of message parsing and authorization.

Do not expose a generic `call_host_function`, arbitrary Rust callback,
filesystem handle, raw socket, or unrestricted native object to JavaScript.

Each privileged operation requires a specific broker operation and an
explicit authorization policy.

### 5. Browser-owned resource broker

The renderer must not receive `KatzNetworkLoader`, its HTTP client, cookie jar,
worker pool, or other privileged network objects.

The existing `ScriptResourceLoader` abstraction can be retained as a
renderer-side adapter, with its implementation communicating through IPC.

For resource requests:

- The renderer may provide an untrusted resolved destination URL and the
  resource type and fetch semantics required by the web platform.
- The browser derives the initiating origin and browsing context from its
  authoritative document/frame records.
- The broker validates schemes, destinations, redirects, TLS, credentials,
  response limits, and applicable network policy.
- Resource-size limits are selected and enforced by the broker while reading,
  not merely checked after buffering.
- The broker performs CORS validation, including redirect-chain handling.
- The renderer cannot assert that a response passed CORS.
- Cookie and authentication state remain partitioned by the applicable
  profile, Space, session, and site context.
- Cancelled or stale navigation requests cannot update a replacement document.

The renderer must not receive direct filesystem or raw network access.

Clipboard, downloads, permissions, camera, microphone, location, notifications,
USB/Bluetooth, external protocols, and future Web APIs require separate
broker operations and authorization rules. A generic privileged API is not
permitted.

### 6. Sandbox before active content execution

The operating-system sandbox must be established before untrusted document
content is parsed or executed in the renderer.

The renderer must have no unrestricted access to:

- Profile directories, credentials, password stores, or browser secrets.
- Arbitrary filesystem paths.
- Raw sockets or independent network connections.
- Arbitrary process creation or injection.
- Browser UI controls or privileged browser memory.
- Unrelated renderer processes or other browsing contexts.

Any necessary service access must use the broker and an explicitly granted
capability.

Sandbox application must be verified for every supported operating system.
Failure to establish the required sandbox must not silently fall back to
in-process execution.

Until process isolation and sandboxing are implemented, the prototype must
not be represented as safe for untrusted browsing. A build without an enforced
renderer boundary must not execute page-supplied JavaScript as a production
browsing configuration. Any temporary developer override must be explicit
and limited to trusted local test content.

### 7. Navigation and lifecycle

The browser process controls navigation and document replacement.

A navigation creates a new document identity and navigation generation.
Requests from the previous generation are cancelled or rejected.

A cross-origin navigation must receive a renderer assignment consistent with
the new origin and browsing-context key. The previous renderer cannot retain
authority over the replacement document.

On renderer crash or termination:

- Revoke all associated capabilities.
- Cancel outstanding broker requests.
- Release frame and document mappings.
- Prevent stale messages from affecting a replacement renderer.
- Keep browser UI and other renderer processes operational.
- Do not restore ephemeral Ghost state.

Renderer crash reports and diagnostics must not automatically persist page
content, credentials, URLs, or private-session data.

### 8. IPC transport decision deferred

The logical protocol is independent of its operating-system transport.

Select and review a private local IPC transport for each supported OS. Prefer
an OS-authenticated channel established by the browser when launching the
renderer, such as an inherited private channel or a local IPC endpoint with
strict access controls.

Do not use an unauthenticated loopback TCP port or a world-accessible socket
as the renderer trust boundary.

Do not invent a cryptographic protocol. Use operating-system access controls
and vetted platform facilities.

The serialization format and transport dependency require a separate
decision after message-size limits, schema evolution, performance, and
cross-platform security have been evaluated.

## Platform sandbox backend direction

The initial desktop sandbox implementation will use platform-specific
operating-system facilities behind a small Katz sandbox interface.

### Windows desktop

Use AppContainer process creation with:

- A dedicated renderer AppContainer profile.
- No optional network, device, filesystem, or other capabilities by default.
- `STARTUPINFOEX` with `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`.
- `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` to pass only the explicitly required
  renderer IPC handles.
- A Job Object using `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
- Process creation suspended until Job Object assignment and required
  restrictions have succeeded.

The launcher must not use unrestricted inherited handles. If the AppContainer
cannot be created or the process cannot be launched with the required
restrictions, renderer startup must fail closed.

The implementation must use a dedicated platform sandbox crate for narrowly
reviewed Windows API bindings. The workspace-wide unsafe-code prohibition
must not be weakened.

### Linux desktop

Use layered restrictions. The current implementation enters a dedicated user
namespace before the Katz executable starts. The launcher maps the browser
host UID to namespace UID 0 and the first delegated subordinate-GID range to
namespace GID 0, with `setgroups=allow`. It does not create a network namespace.
After the transition, the child denies further `unshare` and `setns` operations.

The current Linux backend applies:

- A parent-side launcher check requiring matching non-root real/effective/saved
  UIDs and GIDs, empty effective/permitted/inheritable capability sets, and
  `no_new_privs` unset. It resolves root-owned, non-group/world-writable
  `unshare` and `setpriv` binaries plus setuid-root `newuidmap` and
  `newgidmap` helpers. Missing helpers or unusable subordinate-ID delegation
  fail closed.
- A user-namespace transition before the Katz executable starts. `unshare`
  maps the browser host UID to namespace UID 0 and uses `--map-groups=auto`
  to map the first delegated subordinate-GID range to namespace GID 0, with
  `setgroups=allow`. `setpriv` clears supplementary groups, sets the primary
  UID/GID to namespace root, drops inheritable/ambient/bounding capabilities,
  locks `SECBIT_NOROOT`, and sets `no_new_privs` before executing Katz. The
  wrapper tools and Katz exec in place, preserving the PID held by the
  browser's `Child` handle and the browser's host UID for parent-side signaling.
- A `pre_exec` hook that attaches the child to an optional delegated cgroup
  and calls `close_range` with `CLOSE_RANGE_CLOEXEC` for descriptors 3 and
  above. It deliberately does not set `no_new_privs` before the mapping
  helpers run. The kernel closes the marked descriptors on the first
  successful exec, before the dynamic loader starts. Standard descriptors
  0 through 2 remain configured for IPC/stdout and stderr; renderer stderr
  is inherited for diagnostics.
- A second descriptor cleanup in the child, followed by verification of the
  exact UID map, the single delegated GID map, `setgroups=allow`, an empty
  supplementary-group list, zero effective/permitted/inheritable/ambient/
  bounding capability sets, locked no-root securebits, and `NoNewPrivs: 1`.
  The child fails before its IPC hello if any credential invariant is false.
- Process limits: a 2 GiB `RLIMIT_AS` virtual-address-space ceiling,
  `RLIMIT_NOFILE` of 128, and disabled core dumps. `RLIMIT_AS` is not a
  resident-memory limit.
- Optional cgroup v2 resource controls when `KATZ_RENDERER_CGROUP_ROOT` is
  configured. The path must identify an administrator-provisioned, empty
  cgroup v2 domain root with `cpu` and `memory` controllers enabled for child
  cgroups. The manager creates one child cgroup per renderer, sets
  `memory.max` to 2 GiB, and sets `cpu.max` to a quota equal to 80% of the
  reported available parallelism over a 100 ms period. The renderer is attached
  to that cgroup in `pre_exec`, before exec; the child cgroup is cleaned up
  after renderer shutdown. An invalid configured root fails closed. Leaving
  the variable unset omits cgroup resource controls.
- Runtime Landlock ABI detection and a read-only filesystem allowlist for
  `/usr` and, when available, `/etc/fonts`. On ABI 6 or later, the ruleset
  also scopes abstract UNIX sockets and signal delivery. The
  `LANDLOCK_RESTRICT_SELF_TSYNC` option is selected on ABI 8 or later.
  The single-threaded-process guard remains in place for compatibility with
  earlier ABIs.
- Seccomp-BPF after `no_new_privs`, installed with thread synchronization.
  The targeted denylist blocks network socket APIs, `io_uring`, executable
  launch, process inspection and escape interfaces, process-directed signal
  APIs, mount and namespace operations, and selected kernel interfaces.
  Selected filesystem metadata mutation syscalls are also denied on
  x86_64 and AArch64. Metadata reads such as `stat`, `fstat`, and `access`
  remain available on permitted paths; the policy does not block every
  possible metadata mutation.
- A clone policy that returns `ENOSYS` for `clone3` and permits `clone` only
  with the required thread-style flags, preserving ordinary thread creation
  while denying process-style and namespace-style clones. On x86_64,
  `fork` and `vfork` are denied.

The browser process owns networking and resource loading; the renderer's
intended resource path is the broker IPC connection. The child installs
Landlock, resource limits, and seccomp-BPF at the beginning of its renderer
entry point, before the IPC hello and before document data is transferred.
If restriction setup fails, the child does not send its hello and the host
cannot proceed with navigation. This is child-applied confinement after
successful `exec`, not parent-applied Landlock/seccomp/resource confinement
at process creation.

The WSL2 development environment reports Landlock ABI 7 and supports
unprivileged seccomp filter installation. The current launcher enters a
dedicated user namespace before the Katz executable starts, maps the browser
host UID to namespace UID 0, and maps the first delegated subordinate-GID
range to namespace GID 0 with `setgroups=allow`. It clears supplementary
groups, drops all capability sets, locks no-root securebits, and sets
`no_new_privs` before exec; the child verifies these credential invariants
before IPC readiness. The child then applies resource limits, Landlock, and
seccomp. The namespace-aware descriptor/credential regression passed. Both
delegated cgroup v2 attachment and CPU/memory enforcement tests were explicitly
run successfully inside a temporary systemd user-service delegation. Those
tests remain ignored in the ordinary workspace suite because they require a
delegated cgroup v2 root. See [implementation status](../implementation-status.md)
for current workspace totals, intentionally ignored test counts, and
platform-specific validation details.

The sandbox and GUI both cross-compile for `aarch64-unknown-linux-gnu`.
Their test binaries also compile with `cargo test --no-run`. These checks
confirm compilation and linking only; they do not execute ARM64 code. Native
ARM64 runtime validation and native Linux distribution/kernel coverage
remain outstanding.

Ordinary WSL shell sessions cannot write the cgroup hierarchy directly.
However, WSL2 systemd 255 successfully provided a temporary delegated user
service with CPU and memory controllers and a dedicated `probe-host` subgroup.
Katz's attachment and enforcement integration tests both passed inside that
delegation. The enforcement test verified CPU throttling through `cpu.stat`
and memory OOM handling through `memory.events` using test-only 1% CPU and
64 MiB memory limits. Both tests remain intentionally ignored in the default
workspace suite because they require delegated cgroup v2. Native Linux
distribution/kernel validation remains outstanding. The current seccomp
policy is a targeted denylist, not a complete syscall allowlist.

At runtime, probe required facilities and fail closed when a required
restriction cannot be installed. Do not silently run an unrestricted renderer.

### Other platforms

macOS, Android, and iOS sandbox implementations remain open decisions.
They must use their respective operating-system security facilities and pass
equivalent process-isolation and broker-authorization tests before being
treated as supported secure renderer platforms.

## Consequences

### Benefits

- A renderer compromise does not automatically grant browser-process
  privileges.
- Browser credentials and persistent profile storage remain outside the
  renderer's address space.
- Privileged operations have explicit authorization points.
- Profile, Space, Ghost, origin, and frame boundaries can be tested centrally.
- The engine can evolve without exposing every internal Rust object to page
  JavaScript.

### Costs and risks

- Process management, IPC, sandboxing, and crash recovery add complexity.
- DOM and renderer state must be communicated through explicit messages.
- Resource loading and rendering may incur IPC overhead.
- Separate renderers increase memory use.
- Each supported OS requires a maintained sandbox implementation.
- A compromised renderer can still abuse capabilities that are too broad or
  incorrectly authorized.

## Migration plan

1. Define typed IPC messages, routing identities, and protocol limits without
   exposing existing browser objects.
2. Introduce a browser-owned renderer process manager and a separate renderer
   executable or process entry point.
3. Establish an authenticated private IPC channel and verify process identity.
4. Launch a renderer with the OS sandbox applied before accepting page content.
5. Move page runtime ownership into the renderer while keeping network,
   cookies, profiles, and privileged services in the browser process.
6. Implement the script-resource broker adapter and validate origin, context,
   redirects, credentials, CORS, and response limits in the browser.
7. Add strict process assignment, origin transitions, frame routing, and
   navigation-generation checks.
8. Add broker operations incrementally for other Web APIs, each with its own
   capability and authorization tests.
9. Remove direct GUI access to renderer internals and replace it with explicit
   renderer messages and browser-owned presentation state.

## Validation and release gates

The current implementation inventory and most recent platform-validation
results are maintained in [implementation status](../implementation-status.md).
That document records per-platform test totals, intentionally ignored tests,
and environment-specific checks. Those results establish prototype behavior
only; they do not satisfy the production release gates below.

The production architecture is not complete until tests demonstrate that:
- A renderer is a distinct operating-system process.
- The sandbox is active before hostile content is processed.
- The renderer cannot read profile files, credentials, or browser secrets.
- The renderer cannot open arbitrary network connections.
- Browser UI and privileged services cannot be controlled by page JavaScript.
- Forged, stale, cross-frame, cross-origin, cross-Space, and cross-profile
  requests are rejected.
- A Ghost renderer cannot obtain persistent profile write capability.
- CORS, redirects, TLS, cookie partitioning, and resource limits are enforced
  by the browser broker.
- Oversized, malformed, unknown, and excessive IPC requests fail safely.
- Renderer crashes revoke capabilities and do not compromise other processes.
- Fuzzing covers IPC decoding and broker authorization.
- Each supported OS has sandbox-specific tests and documented limitations.

Passing these tests is necessary but does not by itself establish complete
browser security or web-standards conformance.

## Open decisions

The following require separate implementation decisions:

- Supported operating-system and sandbox-backend matrix.
- Specific IPC transport and serialization format per platform.
- GPU and media decoder process boundaries.
- Renderer process resource limits and scheduling policy.
- Detailed permission and user-activation policy for each broker operation.
- Whether any future compatibility requirement justifies a narrowly scoped
  relaxation of the initial origin-keyed process policy.

## Implemented resource-request lifecycle controls

The implementation now applies document-context authority to resource
requests for each renderer connection. A navigation commit retires requests
from the previous document; aborting a candidate retires requests issued by
that candidate. The renderer loader fails callbacks for retired requests,
sends cancellation messages carrying the original context, and drains late
response messages without exposing them to the replacement document.

The broker tracks a monotonically increasing request-ID high-water mark per
connection and rejects reused or non-increasing IDs. Its bounded history of
recently completed IDs permits a late cancellation acknowledgement only when
the supplied document context matches. Cancellation also marks requests as
cancelled when their network completion is already queued, suppressing stale
response delivery. These behaviors are covered by browser and broker
regressions. Explicit resource timeout policy remains a separate hardening
item.
