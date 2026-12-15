use katz_dom::{Document, NodeId, NodeKind};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

struct FixtureCase {
    description: String,
    input: String,
    expected_tree: String,
    fragment_context: Option<String>,
    scripting_enabled: bool,
}

#[test]
#[ignore = "Requires external WPT fixtures; set KATZ_WPT_DIR"]
fn compares_wpt_tree_construction_fixtures() {
    let directory =
        env::var("KATZ_WPT_DIR").expect("Set KATZ_WPT_DIR to the WPT parsing/resources directory");

    let directory = PathBuf::from(directory);

    let use_native_fragment_parser = env::var_os("KATZ_WPT_NATIVE_FRAGMENT").is_some();

    #[cfg(not(feature = "native-fragment-test"))]
    assert!(
        !use_native_fragment_parser,
        "Set Cargo feature native-fragment-test to run the native fragment parser."
    );

    println!(
        "Fragment parser mode: {}",
        if use_native_fragment_parser {
            "native experimental"
        } else {
            "existing wrapper"
        }
    );

    let files =
        env::var("KATZ_WPT_FILES").unwrap_or_else(|_| "tests1.dat,comments01.dat".to_owned());

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut total = 0usize;
    let mut fragment_passed = 0usize;
    let mut fragment_failed = 0usize;
    let mut document_passed = 0usize;
    let mut document_failed = 0usize;
    let mut diagnostics = Vec::new();
    let mut fragment_diagnostics = Vec::new();

    for filename in files.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // Only accept filenames, not arbitrary paths.
        if Path::new(filename).file_name().and_then(|s| s.to_str()) != Some(filename) {
            panic!("Invalid WPT fixture filename: {filename}");
        }

        let path = directory.join(filename);
        let source = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("Cannot read {}: {error}", path.display()));

        let cases = parse_fixture_file(&source);

        let mut file_fragment_passed = 0usize;
        let mut file_fragment_failed = 0usize;
        let mut file_document_passed = 0usize;
        let mut file_document_failed = 0usize;
        let mut file_skipped = 0usize;

        println!("{filename}: {} cases found", cases.len());

        for (case_index, case) in cases.iter().enumerate() {
            total += 1;

            if fixture_requires_script_execution(filename) {
                skipped += 1;
                file_skipped += 1;
                println!(
                    "SKIPPED {filename} case {}: expected tree requires JavaScript execution",
                    case_index + 1
                );
                continue;
            }

            let document = parse_fixture_case(case, use_native_fragment_parser);
            let actual_tree = dump_document(&document);

            if actual_tree == case.expected_tree {
                passed += 1;

                if case.fragment_context.is_some() {
                    fragment_passed += 1;
                    file_fragment_passed += 1;
                } else {
                    document_passed += 1;
                    file_document_passed += 1;
                }
            } else {
                failed += 1;

                if case.fragment_context.is_some() {
                    fragment_failed += 1;
                    file_fragment_failed += 1;
                } else {
                    document_failed += 1;
                    file_document_failed += 1;
                }

                if case.fragment_context.is_some() && fragment_diagnostics.len() < 50 {
                    fragment_diagnostics.push(format!(
                        "\nFRAGMENT FAILED {filename} case {}\nDescription: {}\nContext: {:?}\nInput: {:?}\n{}",
                        case_index + 1,
                        case.description,
                        case.fragment_context,
                        case.input,
                        first_difference(&case.expected_tree, &actual_tree)
                    ));
                }

                if diagnostics.len() < 100 {
                    diagnostics.push(format!(
                        "\nFAILED {filename} case {}\nDescription: {}\nInput: {:?}\n{}",
                        case_index + 1,
                        case.description,
                        case.input,
                        first_difference(&case.expected_tree, &actual_tree)
                    ));
                }
            }
        }

        println!(
            "{filename}: fragments {file_fragment_passed} passed /              {file_fragment_failed} failed; documents {file_document_passed}              passed / {file_document_failed} failed; skipped {file_skipped}"
        );
    }

    println!("\n========== KATZ WPT TREE RESULTS ==========");
    println!("Total cases:  {total}");
    println!("Passed:       {passed}");
    println!("Failed:       {failed}");
    println!("Skipped:      {skipped}");
    println!("Fragment cases: {fragment_passed} passed, {fragment_failed} failed");
    println!("Document cases: {document_passed} passed, {document_failed} failed");
    println!("============================================");

    for diagnostic in diagnostics {
        println!("{diagnostic}");
    }

    println!("\n========== FRAGMENT FAILURE DETAILS ==========");
    for diagnostic in fragment_diagnostics {
        println!("{diagnostic}");
    }

    assert!(
        total > 0,
        "No WPT cases were discovered. Check KATZ_WPT_DIR and KATZ_WPT_FILES."
    );

    assert_eq!(
        failed, 0,
        "{failed} WPT DOM tree comparisons failed. See diagnostics above."
    );
}

// These WPT fixtures expect script execution and live DOM mutation.
// The parser currently tests scripting modes but does not execute JavaScript.
fn fixture_requires_script_execution(filename: &str) -> bool {
    matches!(
        filename,
        "scripted_adoption01.dat"
            | "scripted_ark.dat"
            | "scripted_foster01.dat"
            | "scripted_webkit01.dat"
    )
}

fn parse_fixture_case(case: &FixtureCase, use_native_fragment_parser: bool) -> Document {
    #[cfg(not(feature = "native-fragment-test"))]
    let _ = use_native_fragment_parser;

    match &case.fragment_context {
        Some(context) => {
            let mut parts = context.split_whitespace();

            match parts.next() {
                Some("svg") => {
                    let context_tag = parts.next().unwrap_or("svg");

                    #[cfg(feature = "native-fragment-test")]
                    if use_native_fragment_parser {
                        return katz_html::parse_fragment_native_with_scripting(
                            &case.input,
                            katz_dom::ElementNamespace::Svg,
                            context_tag,
                            case.scripting_enabled,
                        );
                    }

                    katz_html::parse_fragment_in_namespace_with_scripting(
                        &case.input,
                        katz_dom::ElementNamespace::Svg,
                        context_tag,
                        case.scripting_enabled,
                    )
                }

                Some("math") => {
                    let context_tag = parts.next().unwrap_or("math");

                    #[cfg(feature = "native-fragment-test")]
                    if use_native_fragment_parser {
                        return katz_html::parse_fragment_native_with_scripting(
                            &case.input,
                            katz_dom::ElementNamespace::MathMl,
                            context_tag,
                            case.scripting_enabled,
                        );
                    }

                    katz_html::parse_fragment_in_namespace_with_scripting(
                        &case.input,
                        katz_dom::ElementNamespace::MathMl,
                        context_tag,
                        case.scripting_enabled,
                    )
                }

                _ => {
                    #[cfg(feature = "native-fragment-test")]
                    if use_native_fragment_parser {
                        return katz_html::parse_fragment_native_with_scripting(
                            &case.input,
                            katz_dom::ElementNamespace::Html,
                            context,
                            case.scripting_enabled,
                        );
                    }

                    katz_html::parse_fragment_with_scripting(
                        &case.input,
                        context,
                        case.scripting_enabled,
                    )
                }
            }
        }

        None => katz_html::parse_with_scripting(&case.input, case.scripting_enabled),
    }
}

fn parse_fixture_file(source: &str) -> Vec<FixtureCase> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut cases = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        while index < lines.len() && lines[index].is_empty() {
            index += 1;
        }

        if index >= lines.len() {
            break;
        }

        let mut description = String::new();

        if lines[index] == "#description" {
            index += 1;
            let mut description_lines = Vec::new();

            while index < lines.len() && lines[index] != "#data" {
                description_lines.push(lines[index]);
                index += 1;
            }

            description = description_lines.join("\n");
        }

        if index >= lines.len() || lines[index] != "#data" {
            index += 1;
            continue;
        }

        index += 1;

        let mut input_lines = Vec::new();

        while index < lines.len() && lines[index] != "#errors" {
            input_lines.push(lines[index]);
            index += 1;
        }

        if index >= lines.len() {
            break;
        }

        let input = input_lines.join("\n");
        index += 1; // Skip #errors.

        // The errors section contains expected parse-error descriptions.
        // Katz does not expose parse-error reporting yet.
        while index < lines.len() && !is_metadata_marker(lines[index]) {
            index += 1;
        }

        let mut scripting_enabled = true;
        let mut fragment_context = None;
        let mut expected_lines = Vec::new();
        let mut found_document = false;

        while index < lines.len() {
            match lines[index] {
                "#new-errors" => {
                    index += 1;

                    while index < lines.len() && !is_metadata_marker(lines[index]) {
                        index += 1;
                    }
                }

                "#document-fragment" => {
                    index += 1;

                    if index < lines.len() {
                        fragment_context = Some(lines[index].trim().to_owned());
                        index += 1;
                    }
                }

                "#script-off" => {
                    scripting_enabled = false;
                    index += 1;
                }

                "#script-on" => {
                    scripting_enabled = true;
                    index += 1;
                }

                "#document" => {
                    found_document = true;
                    index += 1;

                    // Preserve blank lines inside multiline quoted text nodes.
                    let mut inside_multiline_text_node = false;

                    while index < lines.len() {
                        let line = lines[index];
                        let text_node_line = line.strip_prefix('|').map(str::trim_start);
                        let starts_text_node =
                            text_node_line.is_some_and(|tree_line| tree_line.starts_with('"'));

                        if line.is_empty() && !inside_multiline_text_node {
                            break;
                        }

                        if inside_multiline_text_node {
                            if line.ends_with('"') {
                                inside_multiline_text_node = false;
                            }
                        } else if text_node_line.is_some_and(|tree_line| {
                            tree_line == "\"" || (starts_text_node && !tree_line.ends_with('"'))
                        }) {
                            inside_multiline_text_node = true;
                        }

                        expected_lines.push(line);
                        index += 1;
                    }

                    break;
                }

                "" => {
                    index += 1;
                }

                _ => {
                    index += 1;
                }
            }
        }

        if found_document {
            cases.push(FixtureCase {
                description,
                input,
                expected_tree: expected_lines.join("\n"),
                fragment_context,
                scripting_enabled,
            });
        }
    }

    cases
}

#[test]
fn fixture_parser_preserves_blank_lines_inside_multiline_text_nodes() {
    let source = "#data\nx\n#errors\n#document\n| <html>\n|   <body>\n|     \"\n\n\"\n";
    let cases = parse_fixture_file(source);

    assert_eq!(cases.len(), 1);
    assert_eq!(
        cases[0].expected_tree,
        "| <html>\n|   <body>\n|     \"\n\n\""
    );
}

#[test]
fn fixture_parser_records_scripting_mode_per_case() {
    let source = "#data\nx\n#errors\n#script-off\n#document\n| <html>\n\n\
                  #data\ny\n#errors\n#script-on\n#document\n| <html>\n\n\
                  #data\nz\n#errors\n#document\n| <html>\n";

    let cases = parse_fixture_file(source);

    assert_eq!(cases.len(), 3);
    assert!(!cases[0].scripting_enabled);
    assert!(cases[1].scripting_enabled);
    assert!(cases[2].scripting_enabled);
}

#[test]
fn script_execution_fixture_filter_is_explicit() {
    assert!(fixture_requires_script_execution("scripted_adoption01.dat"));
    assert!(fixture_requires_script_execution("scripted_ark.dat"));
    assert!(fixture_requires_script_execution("scripted_foster01.dat"));
    assert!(fixture_requires_script_execution("scripted_webkit01.dat"));

    assert!(!fixture_requires_script_execution("noscript01.dat"));
    assert!(!fixture_requires_script_execution("tests16.dat"));
    assert!(!fixture_requires_script_execution("scriptdata01.dat"));
}

fn is_metadata_marker(line: &str) -> bool {
    matches!(
        line,
        "#new-errors" | "#document-fragment" | "#script-off" | "#script-on" | "#document"
    )
}

fn dump_document(document: &Document) -> String {
    let mut lines = Vec::new();

    let root = document.root();

    if let Some(root_node) = document.get(root) {
        for child in root_node.children() {
            dump_node(document, *child, 0, &mut lines);
        }
    }

    lines.join("\n")
}

fn dump_node(document: &Document, id: NodeId, depth: usize, lines: &mut Vec<String>) {
    let Some(node) = document.get(id) else {
        return;
    };

    let indentation = " ".repeat(depth * 2);

    match node.kind() {
        NodeKind::Document => {
            for child in node.children() {
                dump_node(document, *child, depth, lines);
            }
        }

        NodeKind::DocumentFragment => {
            lines.push(format!("| {indentation}content"));

            for child in node.children() {
                dump_node(document, *child, depth + 1, lines);
            }
        }

        NodeKind::DocumentType {
            name,
            public_identifier,
            system_identifier,
            ..
        } => {
            let serialized = if public_identifier.is_some() || system_identifier.is_some() {
                format!(
                    "<!DOCTYPE {name} \"{}\" \"{}\">",
                    public_identifier.as_deref().unwrap_or(""),
                    system_identifier.as_deref().unwrap_or("")
                )
            } else {
                format!("<!DOCTYPE {name}>")
            };

            lines.push(format!("| {indentation}{serialized}"));
        }

        NodeKind::Element(element) => {
            let serialized_name = match element.namespace {
                katz_dom::ElementNamespace::Html => element.tag_name.clone(),
                katz_dom::ElementNamespace::Svg => {
                    format!("svg {}", element.tag_name)
                }
                katz_dom::ElementNamespace::MathMl => {
                    format!("math {}", element.tag_name)
                }
            };

            lines.push(format!("| {indentation}<{serialized_name}>"));

            // WPT sorts attributes lexicographically by UTF-16 code units.
            let mut attributes: Vec<_> = element.attributes.iter().collect();

            attributes
                .sort_by(|left, right| left.name.encode_utf16().cmp(right.name.encode_utf16()));

            let attribute_indentation = " ".repeat((depth + 1) * 2);

            for attribute in attributes {
                lines.push(format!(
                    "| {attribute_indentation}{}=\"{}\"",
                    attribute.name, attribute.value
                ));
            }

            if let Some(fragment) = element.template_contents {
                dump_node(document, fragment, depth + 1, lines);
            }

            for child in node.children() {
                dump_node(document, *child, depth + 1, lines);
            }
        }

        NodeKind::Text(text) => {
            lines.push(format!("| {indentation}\"{text}\""));
        }

        NodeKind::Comment(text) => {
            lines.push(format!("| {indentation}<!-- {text} -->"));
        }
        NodeKind::ProcessingInstruction { target, data } => {
            lines.push(format!("| {indentation}<?{target} {data}?>"));
        }
    }
}

fn first_difference(expected: &str, actual: &str) -> String {
    let expected_lines: Vec<&str> = expected.split('\n').collect();
    let actual_lines: Vec<&str> = actual.split('\n').collect();

    let maximum = expected_lines.len().max(actual_lines.len());

    for index in 0..maximum {
        let expected_line = expected_lines.get(index);
        let actual_line = actual_lines.get(index);

        if expected_line != actual_line {
            return format!(
                "First tree difference at line {}:\nExpected: {:?}\nActual:   {:?}\n\nExpected tree:\n{}\n\nActual tree:\n{}",
                index + 1,
                expected_line,
                actual_line,
                expected,
                actual
            );
        }
    }

    "Trees differ, but no individual line difference was found.".to_owned()
}
