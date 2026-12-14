//! Main orchestration entry point for Katz Browser.

use katz_dom::Document;

#[derive(Clone, Copy, Debug, Default)]
pub struct KatzEngine;

impl KatzEngine {
    pub fn new() -> Self {
        Self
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
