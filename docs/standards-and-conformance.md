# Standards and conformance plan

## Rule

Katz implements web standards itself. It may read public specifications, use public test suites, and compare behavior with other browsers for interoperability. It must not copy or embed another browser engine's implementation.

## Standards sources

- **HTML, DOM, Fetch, URL, Encoding, Storage, Service Workers:** WHATWG Living Standards.
- **CSS:** W3C CSS Working Group specifications (syntax, cascade, selectors, box model, flexbox, grid, fonts, transforms, animations, containment, fragmentation, and related modules).
- **JavaScript:** TC39 ECMAScript (ECMA-262) and ECMA-402 Internationalization API.
- **Web IDL:** W3C Web IDL for the interface binding model.
- **Graphics:** Khronos specifications for WebGL and related APIs; W3C specifications for Canvas and WebGPU integration as applicable.
- **Networking and security:** IETF HTTP, TLS, DNS, URI, certificate, and security-related RFCs.
- **Accessibility:** WAI-ARIA and relevant platform accessibility API guidance.
- **Media:** relevant W3C/WHATWG APIs plus codec/container specifications and licensed platform codec interfaces.

Specifications evolve. Pin each implementation target to a dated revision or living-standard snapshot in the project specification ledger, track upstream changes, and document deliberate deviations.

## Conformance suites

### Web Platform Tests (WPT)

Use WPT as the primary cross-browser conformance suite for the web platform. WPT is designed so tests can run across browsers and give implementers confidence that behavior matches platform expectations. Integrate it as a pinned test dependency and run relevant subsets in CI. See https://web-platform-tests.org/ and https://github.com/web-platform-tests/wpt.

### Test262

Use Test262 for ECMAScript language and built-in conformance, plus ECMA-402 tests where applicable. Test262 is an official ECMA-262/ECMA-402 conformance suite; its README described over 50,000 test files as of May 2025. See https://github.com/tc39/test262.

### MDN Browser Compatibility Data

Use MDN's Browser Compatibility Data (BCD) as a discovery/indexing source to help prioritize features and explain expected support. It is not an implementation specification and does not replace WPT or the underlying standards. It covers APIs, CSS, HTML, JavaScript, WebAssembly, and other feature families. See https://github.com/mdn/browser-compat-data.

### Interop project

Track the current Interop focus areas to prioritize features with high real-world interoperability value. Use its testable standards-based focus areas as a prioritization input, not as the sole definition of browser completeness. See https://github.com/web-platform-tests/interop.

## Feature implementation record

Every feature must have a record with:

- Standard and section/reference.
- Feature status: proposed, in progress, implemented, tested, shipped, or deferred.
- WPT/Test262 test coverage and known failures.
- Security/privacy implications.
- Performance cost and benchmark coverage.
- Known site-compatibility dependencies.
- Open questions and deviations.

## Conformance gates

- No feature is called “supported” based only on a happy-path demo.
- A feature is marked implemented only after unit tests, relevant WPT/Test262 tests, and regression coverage pass.
- Standards updates trigger impact review, targeted test reruns, and documented version notes.
- Interop failures are triaged by specification area and severity.
- Do not suppress a failing test merely to improve a score; document upstream test bugs or justified differences.

## Compatibility policy

If a site depends on non-standard behavior, first determine whether it is a bug in Katz, a site bug, or established web-compat behavior. The WHATWG Compatibility Standard explicitly documents some de facto web-compat behaviors. Implement a compatibility quirk only when evidence supports it, with a regression test and clear scope. Prefer standard behavior for new content.
