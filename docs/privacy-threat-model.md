# Privacy threat model

## Assets to protect

- Browsing history, searches, open tabs, bookmarks, and downloads metadata.
- Cookies, local storage, IndexedDB, cache, service workers, and other site state.
- IP address and DNS queries (to the extent the browser can influence them).
- Device and browser fingerprint signals.
- Credentials, autofill, permissions, and profile separation.
- Browser/renderer process boundaries, compatibility-rule integrity, and update signing keys.
- User trust: no hidden data export or misleading privacy claims.

## Adversaries and risks

| Threat | Baseline mitigation | Residual risk / honest disclosure |
|---|---|---|
| Third-party tracking scripts and pixels | Maintained network filter lists; block known trackers | First-party analytics, new trackers, and allow-listed scripts can remain |
| Cross-site cookie/storage tracking | Partition cookies, cache, and storage by top-level site | Browser implementation bugs or unpartitioned API state can still leak |
| Tracking parameters in links | Strip known parameters before navigation | Unknown parameters and site-specific identifiers may remain |
| Browser fingerprinting | Standardize or limit signals; letterbox screen size in Hardened mode | OS, hardware, fonts, GPU, and behavioral signals can still distinguish users |
| WebRTC IP leakage | Restrict candidate exposure; test local and public IP behavior | Network configuration and calling apps may affect connectivity; proxy/VPN is separate |
| DNS / network observer | Optional secure DNS and proxy support | A browser cannot hide all network metadata from an ISP, employer, or local network |
| Malicious web page / JavaScript | Memory-safe original runtime, low-privilege renderer sandbox, site isolation, strict capability IPC, fuzzing | Engine zero-days, logic bugs, and sandbox escapes remain possible; JavaScript is not made risk-free |
| Malvertising / third-party scripts | Katz Shield network blocking, maintained ad/malware lists, sandboxed ad frames, strict third-party script controls | Unknown or first-party-served malicious scripts may evade lists; a third-party `<script>` tag executes with the embedding page's privileges |
| Parser / JIT / codec exploit | Fuzzing, memory-safe language, sandboxing, reviewed dependencies, delayed JIT | Unsafe FFI, codec/GPU drivers, and logic errors remain attack surfaces |
| Malicious compatibility rule | Signed declarative rules, narrow origin scope, provenance, expiry, regression tests | Rule signing/maintenance infrastructure can be compromised; executable adapters are high risk |
| Compatibility downgrade | Per-site, temporary changes; no bypass of TLS, sandbox, same-origin policy, or CSP | Some privacy controls may be relaxed for a site; show and log the change locally |
| Malicious or overprivileged extension | Minimal extension support, permission prompts, process boundaries | Extensions with broad access can see page data; make this risk explicit |
| Local device access | Full-disk encryption is an OS responsibility; ephemeral profile and secure local storage | Downloads, screenshots, OS backups, malware, and physical access are outside browser-only guarantees |
| Ghost data reaches persistent profile | Mandatory context key and storage-service write authorization; ephemeral storage backend; instrumentation tests | OS swap, hibernation, kernel dumps, privileged malware, and forensic RAM recovery remain outside browser-only guarantees |
| Ghost session data leaks through crash/telemetry | Disable private crash dumps, restore, sync and persistent diagnostics; no browsing telemetry | OS-level crash collection or third-party monitoring may still capture process/system information |
| Cross-Space account leakage | Partition all origin state and key process reuse/IPC by ProfileId + SpaceId + site | IP/device fingerprint, account metadata and website-side systems may still correlate activity |
| OS passkey provider crosses Spaces | Explicitly label the OS credential provider; test and document each platform; avoid silent credential selection | A shared platform authenticator may expose credentials across browser Spaces |
| Cloud/operator collection | No history telemetry; local-first defaults; opt-in diagnostics | Update infrastructure may see minimal request metadata; document retention and logs |

## JavaScript security policy

See [JavaScript security model](javascript-security.md) for the threat model, renderer privilege boundary, advertising defenses, JIT policy, and security tests. Do not claim JavaScript, ad blocking, Ghost Mode, or interpreter-only mode is risk-free.

## Fingerprinting policy

Do not ship random values for every API call as a shortcut. Naive randomization can create an unusual and therefore more identifying fingerprint, break web applications, and cause inconsistent rendering. Prefer reducing high-entropy signals and making large groups of users look alike. Test within-session consistency and cross-site unlinkability.

## Compatibility privacy policy

- Run failure diagnosis locally by default.
- Never upload page source, page text, password fields, cookies, tokens, request bodies, or full URLs as telemetry.
- Explain when a workaround changes browser identity, storage behavior, permission exposure, or fingerprinting protection.
- Apply compatibility changes to the narrowest origin scope and make them reversible.
- Never use compatibility mode to disable core security protections.
- Any diagnostic report must be previewed, redacted, and explicitly approved.

## Ephemeral-session and Multi Mode policy

- Ghost Mode prevents Katz from intentionally persisting browsing/session data in normal Katz profiles; it does not promise deletion from websites, networks, operating systems, external monitoring tools, RAM, swap, or hibernation files.
- All Ghost session storage APIs must fail closed if an ephemeral context attempts a persistent write.
- Ghost downloads are temporary by default. Persistent exports require explicit user action and destination confirmation.
- Never persist Ghost URLs, titles, queries, form values, cookies, tokens, tab state, credentials, or compatibility overrides.
- Spaces partition Katz-managed state, not public IP or physical device identity. Avoid marketing Spaces as anonymity or unlinkability.
- Do not claim OS-backed passkeys are Space-isolated without platform-specific evidence.

## Network anonymity policy

- Direct browsing does not hide the user's public IP from destination sites.
- A VPN/proxy changes network observer and trust assumptions; it does not make the browser itself anonymous.
- Tor routing, if added, must be an explicit, separately reviewed mode with clear latency and compatibility warnings.
- Never label ordinary private browsing as “anonymous.”

## Data minimization rules

- Do not collect URLs, page titles, search queries, referrers, typed text, or browsing history.
- Do not generate a stable advertising ID.
- Keep privacy and compatibility dashboards local.
- Crash dumps can contain page text, URLs, credentials, or memory fragments: require explicit opt-in, scrub by default, and show what will be uploaded.
- Update checks should use a minimal signed manifest protocol and avoid stable per-install identifiers.

## Required verification

- PrivacyTests.org state partitioning, tracker-content, tracking-parameter, and fingerprint tests.
- EFF Cover Your Tracks and other publicly documented fingerprinting tests.
- BrowserLeaks-style checks for WebRTC, DNS, canvas, WebGL, and font exposure.
- Cross-site tests for cookies, local storage, Cache API, IndexedDB, service workers, and client hints.
- Fuzz HTML, CSS, JS, image, font, media, URL, HTTP, and IPC parsers.
- Regression tests for permission prompts, private-profile teardown, URL cleanup, site exceptions, and compatibility profile expiry.
