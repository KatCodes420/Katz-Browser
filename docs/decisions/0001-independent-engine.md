# ADR-0001: Build an independent browser engine

- Status: accepted as the product direction; implementation details remain to be validated.
- Date: 2026-12-14

## Context

Katz Browser is intended to be a privacy-first, high-performance everyday browser. A Chromium/CEF/WebView wrapper would inherit a mature compatibility surface but would not meet the independence goal. A full engine fork would retain upstream engine code and maintenance coupling. The product direction is to own the browser's rendering and JavaScript engines.

## Decision

Build the browser shell and web engine from original Katz code, guided by public web standards and conformance suites. Do not embed, fork, wrap, or vendor Chromium/Blink/V8, Gecko/SpiderMonkey, WebKit/JavaScriptCore, CEF, Electron, Servo, Ladybird, or another browser engine.

Use Rust as the default implementation language unless a documented subsystem-specific reason justifies otherwise. Low-level infrastructure dependencies may be used for TLS/cryptography, font shaping, codecs, GPU access, compression, and OS integration, subject to security/license review and an SBOM. Do not implement cryptography from scratch.

## Compatibility decision

Katz will use one engine. Chrome-compatible behavior is a scoped compatibility profile over Katz's engine, not a second renderer and not a handoff to an installed or remote Chrome browser. The compatibility system must detect, explain, and repair issues inside Katz whenever safely possible.

## Consequences

### Benefits

- Independent implementation and control over privacy, security, and compatibility behavior.
- No dependency on another browser vendor's engine release or architecture.
- A clear opportunity to improve web interoperability through standards-first implementation.

### Costs and risks

- A complete modern browser is a major, multi-year engineering project.
- Early versions will support fewer sites and likely perform worse on JavaScript-heavy workloads than mature engines.
- The project owns the full security, accessibility, media, networking, standards, and update burden.
- A new engine may encounter site-specific quirks and feature detection patterns that require careful compatibility work.

## Validation

- Maintain an explicit no-browser-engine dependency check in CI and dependency review.
- Track standards through a specification ledger.
- Run WPT and Test262 continuously.
- Publish known limitations, compatibility repair success/false-positive rates, security test results, and reproducible performance data.
- Revisit this decision only through a public architecture decision record; no temporary fallback to another engine is permitted.
