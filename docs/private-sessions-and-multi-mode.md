# Ghost Mode and Multi Mode

## Product decision

Katz Browser will provide two first-class, engine-integrated features:

- **Ghost Mode (True Incognito):** an ephemeral browsing session with a hard boundary against writing browsing data into any persistent Katz profile.
- **Multi Mode (Spaces):** multiple concurrent, independently authenticated browsing contexts for the same websites, within one Katz installation and window.

These features must be implemented in the browser's profile, storage, network, process, and permission architecture. They are not extensions and must not depend on websites cooperating.

## 1. Ghost Mode — product promise

### Core invariant

A Ghost session must not write browsing/session data to persistent Katz profile storage. When the session ends, Katz destroys its in-memory session state, temporary storage keys, temporary files, and temporary downloads. Ghost sessions are not included in session restore, browser sync, history, autocomplete, password saving, or ordinary crash diagnostics.

The guarantee is deliberately scoped: Katz can prevent its own normal operation from persisting the session. It cannot guarantee that RAM contents are forensically erased, that the operating system never pages memory to disk, or that other software, kernel crash dumps, hibernation, keyloggers, screenshots, clipboard history, DNS resolvers, network observers, or websites do not record activity. The UI and documentation must explain these limits. Ghost Mode is not network anonymity.

### Data handling matrix

| Data | Ghost Mode policy |
|---|---|
| Browsing history, typed URLs, search terms, autocomplete | Never persist; never merge into normal profile |
| Cookies and authentication state | Session-only; isolated from every normal profile and other Ghost sessions |
| HTTP cache, images, fonts, media cache | Memory-only by default; any encrypted spill storage must use a session-only key that is destroyed at teardown |
| localStorage, sessionStorage, IndexedDB | Session-scoped; delete at teardown |
| CacheStorage, service workers, shared workers | Session-scoped; stop workers and delete registrations/data at teardown |
| Web SQL or other legacy storage | If implemented, session-scoped and deleted at teardown |
| Permissions, notification grants, device grants | Session-only; revoked at teardown; notifications blocked by default |
| Passwords typed into forms | Never offer to save; never write to password vault or autofill history |
| Existing saved passwords / passkeys | Do not read or offer by default; any later opt-in must be explicit and must not save new credentials |
| Form entries, search suggestions, address-bar suggestions | Never persist or feed normal-profile suggestions |
| Bookmarks created in Ghost | Session-only scratch bookmarks; explicit export is required to persist one |
| Download list and metadata | Session-only; never add to normal download history |
| Downloaded files | Temporary directory by default and deleted at session end; persistent save requires an explicit “Save outside Ghost Mode” action and destination confirmation |
| Print-to-file / export | Treat as explicit persistent export; show destination and confirmation |
| Browser sync and cloud account | Disabled for the session; no page data or history sync |
| Crash recovery / tab restore | Disabled; do not serialize URLs, page state, form values, storage, or renderer memory |
| Crash reports / diagnostics | No automatic reports; private-session diagnostics remain in memory and are discarded unless user explicitly reviews and exports a redacted report |
| Telemetry | No browsing telemetry; routine update checks must not include session identifiers, URLs, or usage events |
| Compatibility rules | Read globally trusted rule bundles, but session overrides and learned fixes remain session-only unless user explicitly saves a sanitized site rule outside Ghost Mode |

### Storage enforcement design

- Create a unique `GhostSessionId` for each session.
- Every browser storage operation must carry a mandatory `BrowsingContextId` containing `ProfileId`, optional `SpaceId`, and `SessionKind` (`Persistent` or `Ephemeral`).
- The storage coordinator owns the only persistent write capability. An ephemeral context receives no capability to write to a persistent profile path or database.
- Use distinct memory-backed databases, cookie jars, caches, worker registries, permission stores, download directories, and network authentication caches for Ghost.
- Make APIs fail closed: if session classification is absent or invalid, deny the write rather than defaulting to the normal profile.
- Enforce this boundary at the storage service, not just in UI code or renderer conventions.
- Prefer RAM-backed storage. If large temporary objects need encrypted spill storage, create a random per-session data-encryption key held only in volatile memory, encrypt every spill file, never store the key in the profile, and destroy the key during teardown. Deleting ciphertext is best-effort cleanup, not a claim of forensic erasure.
- Where supported, protect sensitive key pages from swapping using OS facilities, but document that swap, hibernation, kernel dumps, and privileged malware remain outside the guarantee. Do not silently change system-wide OS settings.
- Disable disk-backed logging, minidumps, automatic crash uploads, persistent performance traces, and session restoration for Ghost renderer/browser processes.

### Lifecycle

1. User explicitly opens Ghost Mode; Katz creates a new ephemeral session, unrelated to any existing normal profile or Ghost session.
2. All new tabs, windows, popups, workers, downloads, permissions, and compatibility state inherit the session context unless the user explicitly exports data.
3. Closing an individual Ghost window does not end a session if other Ghost windows or background work remain. The UI displays the active-session count.
4. “End Ghost Session” closes all associated tabs, stops workers and network jobs, revokes grants, flushes only required in-memory cleanup, destroys temporary encryption keys, purges temporary directories, and destroys session stores.
5. Closing the last Ghost window ends the session automatically after controlled teardown. A configurable inactivity timeout may be offered, but never silently terminate an active download or unsaved user action.
6. On crash or power loss, the browser must not restore Ghost tabs. At next launch, it removes any stale encrypted scratch files whose session key no longer exists. OS-level swap/hibernation caveats still apply.

### UI and user education

- Use a visibly distinct Ghost window and icon.
- Show a persistent banner that the current session is temporary and isolated.
- Provide “End Ghost Session” as a clear one-action command.
- Explain persistent exports before saving files, bookmarks, or reports.
- Show a short, plain-language reminder: “Katz won't save this session to your browser profile. Websites, accounts, your network, and your operating system may still record activity.”
- Do not use words such as “untraceable,” “anonymous,” “forensic-proof,” or “leaves absolutely no trace.”

## 2. Multi Mode — Spaces

### Core purpose

Multi Mode lets a user stay signed into several accounts on the same origin at the same time. Example: two or more YouTube/Google accounts, multiple work email accounts, separate social accounts, or personal/work admin accounts.

A Space is a named, color-coded browsing context with its own first-party and third-party site state. It is not merely a tab group and is not just a separate cookie jar.

### Required isolation boundary

The isolation key must include the profile and Space identity. At minimum, the following are separate between Spaces:

- Cookies, including partitioned cookies and authentication cookies.
- localStorage, sessionStorage, IndexedDB, CacheStorage, and other origin storage.
- Service worker registrations, worker caches, shared workers, BroadcastChannel namespaces, and Web Locks.
- HTTP cache, authentication cache, connection authentication state, and per-site client-certificate decisions where applicable.
- Permissions and grants (camera, microphone, location, notifications, clipboard, USB/Bluetooth, etc.).
- Password-manager and autofill data; never autofill credentials from another Space.
- Download history and per-Space download routing.
- Site settings, pop-up exceptions, tracking exceptions, and Katz Compatibility profiles.
- Push subscriptions and notification registrations.
- Browsing history, typed-URL/autocomplete records, session restore metadata, and recently closed tabs.
- Bookmarks and saved site shortcuts, either scoped to a Space or explicitly shared by user choice.
- Network connection pools and HTTP/2 or HTTP/3 connection reuse; do not allow authenticated connection state to cross Space boundaries.

The design must also account for less obvious cross-context channels and state, such as service-worker messaging, SharedWorker reuse, Cache API, DNS/network caches, speculative connections, connection pooling/coalescing, WebAuthn/passkey mediation, and OS-level identity providers. Each must be either partitioned, disabled, or documented with a concrete reason and test.

### Architecture and identity model

- Define a stable `SpaceId` inside a `ProfileId`; do not derive identity from tab position, window color, or hostname.
- Define a `BrowsingContextKey = (ProfileId, SpaceId, SessionKind, TopLevelSite, Origin)` for storage partition decisions. APIs that require a broader scope must name it explicitly and be justified in the design.
- The network service, storage coordinator, service-worker registry, permission manager, password manager, compatibility subsystem, download manager, and session restore service must all receive and validate the same context key.
- Renderer process reuse and IPC authorization must be keyed by profile/Space as well as site/origin. A process or worker from one Space must not gain access to another Space's storage or privileged capabilities.
- Opening the same URL in another Space creates a fresh context and does not copy cookies or login state.
- Tabs inherit their current Space. “Open Link in Space…” and “Open Site in New Space” create a navigation in the chosen context.
- Moving a tab between Spaces must warn that account state does not move; the destination tab opens with the destination Space's existing login or a fresh login.
- Let users assign specific domains to a preferred Space and choose whether external links inherit the current Space or open in the default Space.
- Each Space can be persistent or configured to clear on exit. Deleting a Space must destroy its full state and revoke its permissions.
- History, autocomplete, bookmarks, downloads, and recently closed tabs should be Space-scoped by default; any “All Spaces” view must be an explicit UI aggregation that does not expose one Space to another website or renderer.
- Spaces can be named (for example, `YouTube – Personal`, `YouTube – Work`, `Client A`) and assigned colors/icons. Labels are local metadata, not sent to websites.

### Privacy boundaries and honest limits

Spaces isolate browser-managed state, allowing independent account sessions on the same site. They do not automatically create different network identities or hardware identities. By default, Spaces should use Katz's standardized, consistent browser fingerprinting policy rather than making each Space look artificially unique. Websites may still correlate activity using the same public IP address, device/OS characteristics, timing, account recovery details, or information users disclose.

An optional per-Space proxy/network route may be considered later, with a separate threat model and explicit trust disclosure. A proxy does not make an account anonymous. Do not promise that two Spaces cannot be linked.

Passkeys may be mediated by an operating-system authenticator or hardware security key shared across Spaces. Katz must not claim those credentials are isolated unless the platform authenticator actually supports a per-Space boundary. The UI should show the credential provider and account being requested and avoid silently selecting credentials from another Space.

### YouTube / Google multi-account example

1. Create `YouTube – Personal` and open youtube.com. Sign into personal Google account.
2. Create `YouTube – Work` and open the same URL. It has a separate cookie jar, storage, service workers, and authentication cache, so it starts a separate login flow.
3. Both tabs can remain open and signed in simultaneously.
4. Switching Spaces changes the active browsing context; it does not log the other account out.
5. Google may still associate accounts through its own account systems, shared IP/device signals, or user behavior. Katz only guarantees separation of Katz-managed browser state.

## 3. Ghost Mode + Multi Mode together

- A Ghost session may contain multiple temporary Spaces (for example, temporary Work and Personal identities).
- Those Spaces are children of the Ghost session and cannot attach to or read persistent Spaces.
- All child Spaces, cookies, credentials, site state, downloads, permissions, and compatibility overrides are destroyed when the parent Ghost session ends.
- Promoting a Ghost Space to a persistent Space is an explicit export operation. It must show exactly what will be copied (such as bookmarks or a chosen download); do not copy cookies, authentication tokens, or complete site storage into a normal profile.

## 4. Verification and release gates

### Ghost Mode tests

- Instrument filesystem access and prove that Ghost renderer/browser code cannot write to normal profile paths, databases, logs, caches, or crash-report queues.
- Verify no Ghost URL, title, query, form value, download metadata, or tab state appears in normal history, autocomplete, recent tabs, sync, crash recovery, or telemetry.
- Exercise every storage API: cookies, local/session storage, IndexedDB, CacheStorage, service workers, workers, permissions, HTTP cache, auth cache, notifications, and downloads. Confirm teardown removes all Katz-managed state.
- Test clean close, forced process termination, browser crash, OS shutdown, and restart cleanup.
- Verify that temporary downloads disappear on exit and explicit exports are the only persistent exceptions.
- Verify saved-password autofill and password-save prompts are disabled by default.
- Test compatibility overrides and diagnostics do not escape the Ghost session.

### Multi Mode tests

- Sign into two test accounts on the exact same origin in different Spaces and verify both stay authenticated simultaneously.
- Test isolation for cookies, localStorage, sessionStorage, IndexedDB, CacheStorage, service workers, SharedWorkers, BroadcastChannel, Web Locks, HTTP/auth caches, connection pools, DNS/speculative state, permissions, password vaults, history, autocomplete, bookmarks, downloads, notification subscriptions, and compatibility rules.
- Verify links, popups, redirects, workers, and process reuse cannot cross Space boundaries.
- Verify deletion of one Space does not affect another Space or the parent profile.
- Test passkey and OS authentication behavior on every supported platform and document platform limitations.
- Test Ghost parent + multi-Space child teardown.

### Release gates

- No persistent Ghost-session browsing data in Katz-controlled storage after a clean session end.
- No cross-Space cookie/storage/worker/authentication leakage in the required isolation suite.
- No unresolved critical/high severity issue in the session/profile boundary.
- Publish the exact scope and limitations of each guarantee. Any unimplemented storage surface blocks the corresponding privacy claim.
