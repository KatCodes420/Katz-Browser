//! Main orchestration entry point for Katz Browser.

use katz_dom::Document;

pub use katz_js::{JsError, Runtime as JsRuntime, Value as JsValue};

#[derive(Clone, Copy, Debug, Default)]
pub struct KatzEngine;

impl KatzEngine {
    pub fn new() -> Self {
        Self
    }

    /// Create an isolated JavaScript runtime with no browser or host capabilities.
    pub fn new_js_runtime(&self) -> JsRuntime {
        JsRuntime::new()
    }

    /// Parse HTML using Katz's own HTML and DOM implementations.
    pub fn parse_html(&self, source: &str) -> Document {
        katz_html::parse(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_parses_html() {
        let engine = KatzEngine::new();
        let document = engine.parse_html("<h1>Katz Browser</h1>");

        assert!(document.node_count() >= 3);
    }
}
