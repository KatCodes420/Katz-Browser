# Compatibility detection and repair system

## Product promise

When a website does not work in Katz Browser, Katz should help the user keep using that site inside Katz. The primary action is **diagnose and repair**, not “open another browser.”

Katz has one original engine. A “Chrome-compatible” option is a site-scoped compatibility profile layered over Katz's engine; it does not switch rendering engines, install Chrome, or guarantee that every Chrome-only API has been implemented.

## Compatibility principles

1. **Standards first:** fix missing or incorrect standards behavior in Katz itself when that is the root cause.
2. **Evidence before changes:** do not enable broad workarounds based only on a generic “unsupported browser” banner.
3. **Smallest effective repair:** apply the narrowest fix that addresses the diagnosed issue.
4. **Site-scoped and reversible:** keep fixes limited to the exact origin or site where possible; provide one-click reset and optional expiry.
5. **Privacy-preserving:** diagnose locally. Do not upload URLs, page source, form contents, cookies, or browsing history.
6. **Security-preserving:** never disable the sandbox, certificate validation, same-origin policy, CSP, or other core security controls to make a site work.
7. **Honest labeling:** say what will change and what privacy/security trade-off it introduces.
8. **No engine handoff:** do not open the same page in Chrome, another installed browser, or a remote browser as the default workaround.

## What Katz should detect

### Before and during navigation

- HTTP status and redirect patterns, including server-side blocks or explicit unsupported-browser responses.
- Whether a site branches based on User-Agent or User-Agent Client Hints.
- Required resources that fail to load, blocked requests, TLS/certificate errors, DNS errors, CORS failures, and mixed-content blocks.
- Unsupported MIME types, missing media codecs, and `canPlayType` / media capability failures.

### During parsing and execution

- Unsupported HTML elements/attributes and recoverable parser errors.
- CSS declarations or selectors that Katz does not implement, with the affected element/property where possible.
- JavaScript exceptions such as missing globals, missing methods, failed module loads, and unsupported Web API calls.
- Feature detection patterns, including `in` checks and API capability queries, when they can be observed without changing page semantics.
- WebAssembly, WebGL, WebGPU, workers, service workers, storage, and permission failures.
- Layout/paint issues detectable by engine diagnostics or reproducible tests.

### User-visible symptoms

- Blank or stalled application shell after a successful navigation.
- Repeated reload loop or failed sign-in redirect.
- Video/audio that cannot start or decode.
- Buttons/forms that remain inactive after script errors.
- A site-specific known breakage report from Katz's local/curated compatibility database.

No single signal proves that a site requires Chrome. The diagnosis engine must combine evidence and show confidence (high/medium/low) rather than pretending certainty.

## Repair levels

### Level 0 — Implement the standard correctly

If the failure is caused by a missing or incorrect standards feature, add the feature to Katz's engine, accompanied by conformance tests and security review. This is the preferred permanent fix.

### Level 1 — Standards-based polyfill or API adapter

For a safe, well-understood missing API, offer a compatibility adapter that follows the relevant standard as closely as possible. It must not broaden privileges, weaken origin boundaries, expose extra device data, or silently change network behavior.

### Level 2 — Site-specific web-compat quirk

For a broken site that relies on a browser-specific behavior or a known implementation bug, apply a narrowly scoped quirk such as a CSS compatibility rule, a documented DOM behavior adjustment, or a limited API alias. Record the reason, source, version, expiry/review date, and test case. Fix the underlying engine behavior instead if the site is actually relying on a required standard.

### Level 3 — Site compatibility profile

Offer a temporary, per-site profile with selected compatibility adjustments:

- Chrome-style User-Agent string / Client Hints presentation, only when evidence indicates browser-identification blocking.
- A documented subset of `window.chrome` or related compatibility surface only when implemented safely and needed by a known site.
- Selected CSS/DOM/API aliases implemented as explicit shims.
- Site-scoped storage/cookie compatibility changes, with a privacy warning and automatic expiry option.
- Permission or media capability guidance (for example, explain a missing codec or a blocked camera permission).

Changing the User-Agent does not add Chrome's JavaScript engine, rendering behavior, proprietary APIs, codecs, or security model. Katz must clearly state this.

### Level 4 — Guided workaround when no safe automatic fix exists

Keep the user in Katz and explain the actual blocker. Possible actions include enabling a supported API, changing a site permission, allowing a required first-party resource, using a supported media format, updating Katz, or reporting the compatibility issue. If there is no safe workaround, explain why rather than disabling security protections.

## Chrome-compatible profile design

The profile should be a collection of independently toggleable capabilities, not a giant “pretend to be Chrome” switch. Example toggles:

- Browser identity presentation (UA / UA Client Hints) for this site.
- Known Chrome-facing compatibility aliases.
- Selected standards-based polyfills.
- Site-specific CSS/DOM quirk pack.
- Site-scoped third-party storage exception (high-friction warning; never silently enabled).
- Permission or media compatibility settings.

Default all toggles off. Activate only the minimum set supported by diagnosis. Keep the profile origin-scoped, time-limited by default, visible in the address bar/privacy panel, and easy to reset.

## User experience

When Katz detects a likely compatibility problem, show a non-blocking notice such as:

> **This site may be checking for Chrome.** Katz detected a browser-identification check before the application started. Try a site-only Chrome-compatible profile? This changes the browser identity presented to this site; it does not switch engines or reduce Katz's core security protections.

For an actual runtime failure:

> **Katz found a compatibility issue.** This page called an API that Katz does not support yet. Try a safe compatibility adapter, view the details, or send a privacy-safe diagnostic report.

The repair panel should include:

- What failed (plain-language explanation).
- Evidence and confidence level.
- Proposed fix and its exact scope.
- Any privacy/security trade-off.
- “Try once,” “Always for this site,” and “Not now” actions.
- A reset/revert control and a feedback action.

Never automatically change global browser identity, disable tracking protection globally, permit all cookies, or weaken security settings.

## Compatibility rule format

Use declarative, reviewable rule bundles instead of arbitrary remote JavaScript wherever possible. A rule should define:

- Stable rule ID and version.
- Exact origin match or tightly scoped pattern.
- Detection predicate and required evidence.
- One or more allowed transformations (headers, API adapter registration, CSS quirk, permission prompt, storage exception).
- Declared privacy/security impact.
- Expiry/review date and regression test.
- Publisher signature and provenance.

Arbitrary script injection should not be part of the default rule system. Any exceptional executable adapter must be signed, source-reviewed, sandboxed to the target origin, versioned, auditable, and removable. User-created scripts require an explicit advanced-risk warning.

## Privacy and security constraints

- Run diagnostics locally by default. Offer a report only after redaction preview and explicit consent.
- Never collect page text, password fields, cookies, tokens, request bodies, or full URLs as telemetry.
- Do not use compatibility mode to bypass certificate validation, sandboxing, same-origin policy, CSP, CORP/COEP, or mixed-content protections.
- Treat every remote compatibility pack as code-adjacent and verify signatures, provenance, scope, and rollback.
- A site-specific cookie/storage exception must be temporary, visible, and explain cross-site tracking risk.
- Do not claim that a Chrome UA string makes a site fully Chrome-compatible.

## Success metrics

- Percentage of detected issues resolved inside Katz.
- False-positive rate for “Chrome-only” detection.
- Repair success rate by issue category.
- Median time from failure to suggested repair.
- Percentage of workarounds scoped, reversible, and expired as intended.
- Regression rate: fixes must not break unaffected sites.
- Privacy regressions introduced by compatibility profiles (target: zero unapproved global regressions).
- Count of unresolved top-site compatibility failures, published by category.

## Initial implementation order

1. Create a structured engine diagnostic event format (unsupported feature, exception class, failed resource, permission/network/media failure).
2. Build local per-origin diagnostics and a user-facing compatibility panel.
3. Support manual one-time site overrides (UA identity and a limited set of safe settings).
4. Add signed declarative rule packs and regression fixtures.
5. Add standards-based polyfills/adapters for high-frequency, low-risk failures.
6. Feed recurring failures into the engine roadmap; prefer permanent standards implementation over accumulating quirks.


## Profile and session scoping

Compatibility diagnostics, learned fixes, site exceptions, and identity overrides must be scoped to the complete `BrowsingContextKey` (profile + Space + persistent/ephemeral session + site/origin). A fix learned in one Multi Mode Space must not leak into another Space unless the user explicitly chooses to share the non-sensitive rule. Ghost Mode overrides remain ephemeral and are destroyed with the parent Ghost session. No compatibility rule may copy cookies, authentication tokens, or website storage between contexts.
