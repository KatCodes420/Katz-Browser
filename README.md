# Katz Browser

**An independent, privacy-first web browser with its own browser engine.**

Katz Browser is intended to be built from the ground up. It will not embed, fork, wrap, or depend on Chromium/Blink/V8, Firefox/Gecko/SpiderMonkey, Safari/WebKit/JavaScriptCore, CEF, Electron, Servo, Ladybird, or another browser engine.

> Project status: planning / pre-implementation. This repository blueprint defines the intended product, independent-engine architecture, compatibility system, Ghost Mode, Multi Mode Spaces, threat model, roadmap, and quality gates. It is not yet a working browser build.

## Product principles

1. **Independent engine.** Implement the web platform ourselves from public standards and original code. Do not copy or embed another browser engine.
2. **Standards first.** Correctly implement the WHATWG, W3C, TC39, IETF, and relevant graphics/media specifications. Test against public conformance suites.
3. **Compatibility is our responsibility.** When a site breaks, diagnose the cause and offer a site-scoped workaround inside Katz. Do not send the user to another browser as the default escape hatch.
4. **Private by default.** Block known trackers, partition site state, minimize fingerprinting signals, and explain compatibility trade-offs.
5. **Ghost Mode.** Provide a storage-enforced ephemeral session that does not persist browsing data to normal Katz profiles.
6. **Multi Mode.** Provide independent Spaces so users can stay logged into multiple accounts on the same website at once.
7. **Fast by design.** Use incremental algorithms, parallel work, efficient memory ownership, retained rendering, and rigorous performance profiling.
8. **Secure from the start.** Treat every page as hostile; isolate sites and privileges, sandbox renderer processes, and minimize unsafe code.
9. **No surprise collection.** No browsing-history telemetry, ad-targeting identifiers, or silent sync. Diagnostics are opt-in.
10. **Honest controls.** A compatibility profile changes Katz's behavior; it does not turn Katz into Chrome or provide Chrome's engine.

## Engine independence policy

The project may use carefully reviewed low-level dependencies for non-engine infrastructure such as cryptography/TLS, operating-system APIs, font shaping, image/audio/video codecs, GPU APIs, and development tooling. We will not outsource the browser engine itself. Every dependency must have a documented purpose, license, security posture, and replacement plan where practical. We will not implement cryptography ourselves.

## Intended scope

- Desktop first; the first supported operating system will be selected before implementation.
- Original browser shell and original web engine.
- Original HTML parser/tree builder, DOM, CSS parser/style system, layout, paint/compositor, JavaScript runtime, Web APIs, networking integration, and storage model.
- Built-in privacy protections, Ghost Mode, Multi Mode Spaces, and a local compatibility diagnostics/repair system.
- Mobile is a later project and requires a separate platform and engine-security review.

## Compatibility promise

Katz has one engine. Its compatibility modes are profiles applied to that engine:

- **Standard:** standards-compliant behavior and privacy defaults.
- **Smart Compatibility:** detect breakage, explain the likely cause, and offer minimal site-scoped fixes.
- **Chrome-compat profile:** emulate selected Chrome-facing identifiers and quirks only when evidence shows a site is incorrectly blocking or branching on browser identity. It does not import Chrome code or emulate the full Chrome engine.

A site-specific fix must be reversible, permission-aware, and limited in scope. Katz must prefer implementing the relevant open standard over adding a permanent site workaround.

## Documentation

- [Competitive analysis](docs/competitive-analysis.md)
- [Product requirements](docs/product-spec.md)
- [Independent engine architecture](docs/architecture.md)
- [Compatibility detection and repair](docs/compatibility-system.md)
- [Standards and conformance plan](docs/standards-and-conformance.md)
- [JavaScript security model](docs/javascript-security.md)
- [Privacy threat model](docs/privacy-threat-model.md)
- [Ghost Mode and Multi Mode](docs/private-sessions-and-multi-mode.md)
- [Performance and benchmarking](docs/performance-and-benchmarking.md)
- [Roadmap](docs/roadmap.md)
- [Security policy](SECURITY.md)

## Development status

No executable browser implementation is included in this blueprint. The first implementation milestone is an original engine skeleton with a minimal standards-based HTML/CSS rendering path, a tiny original JavaScript interpreter prototype, a secure process model, and a repeatable conformance-test harness. It is not a Chromium/CEF shell.

## License

No license has been selected yet. Do not assume the project is open-source licensed until the repository owner chooses and adds a license.
