# Performance and benchmarking plan

## Principles

- A single benchmark never defines “fastest.”
- Test the same machine, OS build, power mode, viewport, network conditions, profile state, and workload.
- Katz's engine is independent. Use competing browsers only as external measurement comparators, never as product dependencies.
- Publish raw data, medians, variability, engine revision, test revision, and known limitations.
- Do not promise parity with mature browser engines before data supports it.
- Profile first; optimize the actual bottleneck rather than guessing.

## Benchmark suite

| Dimension | Benchmark / test | What it tells us |
|---|---|---|
| Web app responsiveness | Speedometer 3.x | Interactive app-like workloads and framework responsiveness |
| JavaScript and WebAssembly | JetStream 3 and Test262 performance microbenchmarks where useful | JS/Wasm-heavy runtime behavior; Test262 remains a conformance suite, not a speed ranking |
| Graphics and rendering | MotionMark and WPT visual/reftests | Graphics, animation, rendering and correctness |
| Startup | Cold and warm startup; first-window and new-tab timing | User-perceived launch speed |
| Navigation | Curated page-load set with local network shaping | Real page responsiveness under controlled conditions |
| Memory | 1, 10, and 20 tabs; idle and active; after tab discard | Memory pressure and recovery behavior |
| Battery / energy | Standardized video playback and browsing loop | Power impact and background behavior |
| Background tabs | Timer throttling, CPU, wakeups, network | Whether inactive tabs drain resources |
| Engine microbenchmarks | HTML parse, CSS selector/cascade, layout, paint, JS VM, GC, raster | Which subsystem is limiting progress |

## Benchmark stages and targets

The first targets should be correctness and non-regression, not artificial claims of being faster than established engines.

### Prototype stage

- Publish Katz-only trends for parse, style, layout, paint, JS execution, startup, and memory.
- Establish repeatable test data and regression alerts.
- Do not publish “browser ranking” claims from a handful of microbenchmarks.

### Alpha stage

- Run the same workload on Katz and current stable releases of several major browsers on identical hardware.
- Publish the gaps transparently; treat mature engines as external comparison points only.
- Set subsystem-specific targets after profiling and workload characterization.

### Beta stage

- Define release gates per supported OS and hardware class.
- Require no unexplained material regression versus the previous Katz release.
- Publish a complete benchmark report with medians, distributions, and raw data.
- Set any competitive parity target only after Katz has a representative, stable workload corpus.

## Engineering priorities

- Streaming HTML parser with back-pressure.
- Incremental style recalculation and layout invalidation.
- Efficient DOM/layout memory representation and garbage-collection pause control.
- Retained display lists and dirty-region rasterization.
- Asynchronous image decode and bounded raster worker pools.
- GPU compositor with robust fallback and device-loss handling.
- Fast path for common CSS selectors while preserving full semantics.
- Bytecode interpreter first; profile-driven JIT later, behind a hardened policy.
- Indexed content filter with bounded memory and predictable worst-case behavior.
- Background tab CPU/network/memory policies that do not destroy user work.

## Test protocol

1. Use dedicated, documented hardware for every supported OS and CPU architecture.
2. Record CPU, memory, GPU, OS build, display size/scale, power source, thermal state, Katz commit, standard revision, and competitor versions.
3. Use a clean profile and a normal default profile.
4. Warm up; run enough iterations to report median and spread. Increase sample size for release qualification.
5. Report raw results and scripts; never cherry-pick the best run.
6. Separate synthetic benchmark results from real-site workload outcomes.
7. Track regression history and bisect changes that exceed agreed thresholds.

## Continuous integration

- Run focused unit and performance smoke tests on pull requests.
- Run WPT/Test262 subsets and privacy/security tests on relevant changes.
- Run full regression suites nightly and before releases.
- Flag sustained performance regressions; require an explanation and explicit waiver for accepted trade-offs.
- Keep benchmark results in release artifacts, not just screenshots.

## References

- Speedometer: https://browserbench.org/Speedometer3.1/
- JetStream: https://browserbench.org/JetStream/
- MotionMark: https://browserbench.org/MotionMark/
- Web Platform Tests: https://web-platform-tests.org/
