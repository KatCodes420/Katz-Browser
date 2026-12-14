# Browser competitive analysis (feature research, not an engine dependency plan)

**Research snapshot:** 14 December 2026. Browser scores change with versions, OS, hardware, extensions, and test configuration. The rankings below are evidence for design decisions, not a universal league table.

## What the leading browsers do well

| Browser | Main strength | Useful pattern for Katz Browser | Main trade-off |
|---|---|---|---|
| Brave | Built-in ad/tracker blocking; Chromium compatibility; some fingerprint randomization | Strong protection on by default, Chromium baseline, per-site Shields-style controls | Its independent fingerprint-test results are not as strong as Tor-derived standardization approaches |
| Mullvad Browser | Tor Project anti-fingerprinting work without routing all traffic through Tor | Standardize exposed signals; make hardened mode coherent and predictable | Desktop-only in the cited comparison; private-by-default behavior can mean repeated logins |
| Tor Browser | Network anonymity through Tor; strong fingerprint uniformity | Optional Tor routing and isolation profile | Network routing can add latency; compatibility and convenience trade-offs |
| LibreWolf | Hardened Firefox defaults, uBlock Origin, telemetry removed | Privacy-first settings and clear opt-in diagnostics | Some site compatibility and media/DRM friction |
| Firefox | Total Cookie Protection, flexible Enhanced Tracking Protection and extensions | Site-state isolation, configurable privacy tiers, open ecosystem | Default tracker-content blocking differs from cookie isolation; strict settings can break sites |
| Chrome | Strong Chromium performance, broad compatibility, multi-process architecture | Keep engine current; use sandbox and site isolation; optimize user-perceived responsiveness | Not a privacy-first default configuration |
| Edge | Strong Chromium performance and platform integration | Learn from performance engineering and resource controls | Privacy and platform integration should not be conflated |
| Safari | Efficient WebKit integration and tracking prevention | Low-overhead design and platform power efficiency | Apple-platform-only and not directly comparable to Chromium builds |

## Privacy data: PrivacyTests.org snapshot

The November 9, 2026 desktop run (browser versions below) was summarized by TestMu AI on November 30. It counts **19 tracker-content tests**, **10 device fingerprinting tests**, and **13 settings fingerprinting tests**. These are separate categories. Passing one does not imply passing the others.

| Browser / tested version | Tracker-content tests blocked | Device fingerprint tests passed | Settings fingerprint tests passed | Interpretation |
|---|---:|---:|---:|---|
| Brave 157.1 | 19/19 | 4/10 | 9/13 | Excellent built-in blocking; room to improve standardization of fingerprint signals |
| Firefox 159.0 | 0/19 in Standard mode | 6/10 | 8/13 | Strong cookie isolation is a separate strength; this column measures blocking tracker scripts/pixels |
| Mullvad 16.0 | 19/19* | 8/10 | 12/13 | Strong fingerprint standardization; *uBlock Origin is included |
| Tor 16.0 | 0/19 | 8/10 | 12/13 | Strong fingerprinting and network anonymity; script blocking is not the design's primary method |
| DuckDuckGo 1.214 | 17/19 | 4/10 | 3/13 | Simple built-in blocking, weaker results on these fingerprint tests |
| LibreWolf 159.0 | 19/19* | 8/10 | 11/13 | Strong hardened defaults; *uBlock Origin is included |
| Safari 27.2 | 0/19 in normal windows | 4/10 | 4/13 | Cookie partitioning and Private Browsing protections are not captured by that script-blocking count |

**Important:** a 0/19 tracker-content result does not mean “no privacy.” Firefox and Safari passed all 19 tracking-cookie tests, and Tor isolates sites. They do not block those tested tracker scripts in the same default configuration. Do not collapse these categories into one number.

## Performance data: Speedometer 3.1

BrowseRating's December 7, 2026 snapshot lists the following **macOS ARM** scores (higher is better). It tests five times per browser, discards the best and worst result, and averages the middle three.

| Browser | Version in snapshot | Score | Position among 41 macOS ARM browsers |
|---|---|---:|---:|
| Chrome | 157.0.8103.79 | 55.3 | #2 |
| Vivaldi | 8.3.4191.44 | 52.1 | #5 |
| Brave | 1.99.57 | 51.2 | #9 |
| Edge | 154.0.4258.53 | 50.7 | #11 |
| Firefox | 160.0 | 43.5 | #25 |

This is one platform snapshot, not a claim that Chrome is always fastest or Firefox always slower. Test on the target hardware and compare like-for-like release channels.

## Additional mixed-browser lab test

COMPUTER BILD's July 24, 2026 test of 27 browsers found Brave first overall in its composite result. In individual tests, Chrome led JetStream, Brave led MotionMark, and Edge led Speedometer in that test setup. Those builds were older (for example Brave 1.85 / Chrome 143 / Edge 143), which is why the result is useful as a directional cross-check, not as the current release leaderboard.

## Product conclusion

The comparison identifies features worth learning from, not code or engines to adopt. Katz will implement its own HTML/CSS/JavaScript engine and browser shell. It will not use Chromium, Gecko, WebKit, or any other existing browser engine.

- Brave: integrated tracker blocking and visible per-site controls.
- Mullvad/Tor: fingerprint-signal standardization and coherent hardened profiles.
- Firefox: site-state isolation and understandable privacy controls.
- Chrome/Edge/Safari: performance engineering, process isolation, efficient rendering, and broad standards support as external benchmarks only.
- Katz differentiator: local compatibility diagnosis and reversible site-specific repairs inside our own engine, including a limited Chrome-compatible profile when a site relies on browser identification.
- A transparent benchmark harness, with results published by OS and hardware class.

**Important engineering reality:** a fully independent engine will initially have fewer web APIs and slower JavaScript execution than mature engines. Compatibility and performance must be earned through standards conformance, testing, profiling, and incremental optimization—not assumed from the product name.

## Sources

- PrivacyTests.org issue 106 (desktop versions and detailed tests): https://privacytests.org/archive/issue106/
- TestMu AI, “The Best Browsers for Privacy,” published 30 Nov 2026; its test counts are drawn from PrivacyTests.org's 9 Nov 2026 run: https://www.testmuai.com/blog/best-browsers-for-privacy/
- BrowseRating, Speedometer 3.1 rankings and methodology; last updated 7 Dec 2026: https://browserating.com/
- COMPUTER BILD, “Der schnellste Browser 2026,” 24 Jul 2026: https://www.computerbild.de/artikel/Tests-Software-Der-schnellste-Browser-2026-Browser-00277-26184697.html
- TechRepublic, “Best Privacy Browsers in 2026,” 10 Nov 2026: https://www.techrepublic.com/pt/article/news-best-privacy-browsers-2026/
- Chromium process model and site isolation: https://chromium.googlesource.com/chromium/src/+/main/docs/process_model_and_site_isolation.md
