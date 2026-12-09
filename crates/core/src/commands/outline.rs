//! `hashline outline <file> [--json]` — list the definitions in a file
//! (functions, types, classes, ...) with their line anchors, parsed with
//! tree-sitter. Rust (`.rs`) and Python (`.py`) only; any other extension
//! is a hard `UNSUPPORTED_LANGUAGE` error — outline never silently omits
//! blocks, which is exactly why the heuristic-only outline was rejected
//! (the brace-only resolver enumerates spans for brace languages and has
//! no kind/name extraction at all).
//!
//! Text mode: `OK file=<path> lang=<rust|python> definitions=<n>
//! file_lines=<total>` then one `N:hhhh kind name` row per definition in
//! document order (nested definitions included: methods inside `impl`
//! blocks and classes, inner functions). A file with syntax errors still
//! outlines its valid regions; a `WARN` line says so. JSON mode: the same
//! facts as `{file, hash, language, line_count, definitions:[{n,hash,
//! kind,name}], warning?}`.
//!
//! Definition-line hashes reuse the exact anchor hash `read` shows:
//! [`hash::short_hash_value16_indexed`] on the definition's first line,
//! so an outline row can be pasted straight into a patch anchor.
//! Files over [`OUTLINE_MAX_BYTES`] are refused with the pre-existing
//! `OutlineInputTooLarge` error instead of parsing unbounded input.

use std::io::Write;
use std::path::Path;

use crate::cli::OutlineCmd;
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash;

/// Maximum input size outline will parse (10 MiB). A source file that
/// big is pathological; the bound keeps a hostile or accidental giant
/// file from paying unbounded parse time.
pub const OUTLINE_MAX_BYTES: usize = 10 * 1024 * 1024;

/// One definition in the outline: its first line, that line's anchor
/// hash, its kind, and its name.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct OutlineItem {
    pub n: usize,
    pub hash: String,
    pub kind: &'static str,
    pub name: String,
}

/// Result JSON payload for outline.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct OutlinePayload {
    pub file: String,
    pub hash: String,
    pub language: String,
    pub line_count: usize,
    pub definitions: Vec<OutlineItem>,
    /// Set when the file had syntax errors: the outline covers only the
    /// regions that parsed cleanly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Languages outline knows. Deliberately closed: adding a language means
/// adding its grammar crate, its kind map, and its tests — never a
/// silent fallback to the heuristic resolver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutlineLanguage {
    Rust,
    Python,
}

impl OutlineLanguage {
    fn name(self) -> &'static str {
        match self {
            OutlineLanguage::Rust => "rust",
            OutlineLanguage::Python => "python",
        }
    }

    fn tree_sitter(self) -> tree_sitter::Language {
        match self {
            OutlineLanguage::Rust => tree_sitter_rust::LANGUAGE.into(),
            OutlineLanguage::Python => tree_sitter_python::LANGUAGE.into(),
        }
    }
}

/// Pick the language from the file extension. Anything else is a hard
/// error — never a silent omission.
fn language_for(path: &Path) -> Result<OutlineLanguage, HashlineError> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("rs") => Ok(OutlineLanguage::Rust),
        Some("py") => Ok(OutlineLanguage::Python),
        Some(other) => Err(HashlineError::UnsupportedLanguage {
            path: path.display().to_string(),
            language: other.to_string(),
        }),
        None => Err(HashlineError::UnsupportedLanguage {
            path: path.display().to_string(),
            language: "unknown".to_string(),
        }),
    }
}

/// Refuse inputs over [`OUTLINE_MAX_BYTES`] with the pre-existing
/// `OutlineInputTooLarge` error.
fn check_size(path: &Path, len: usize) -> Result<(), HashlineError> {
    if len > OUTLINE_MAX_BYTES {
        return Err(HashlineError::OutlineInputTooLarge {
            path: path.display().to_string(),
            actual: len,
            limit: OUTLINE_MAX_BYTES,
            unit: "bytes",
        });
    }
    Ok(())
}

/// Map a tree-sitter node kind to the outline kind label, or `None` when
/// the node is not a definition. Kept in one place so the Rust and Python
/// maps stay consistent.
fn item_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "function_item" => "fn",
        "impl_item" => "impl",
        "struct_item" => "struct",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "mod_item" => "mod",
        "type_item" => "type",
        "const_item" => "const",
        "static_item" => "static",
        "macro_definition" => "macro",
        "function_definition" => "def",
        "class_definition" => "class",
        _ => return None,
    })
}

/// The definition's name: the `name` field, except `impl` blocks, whose
/// name is the implemented type (`impl Foo` / `impl Trait for Foo` both
/// outline as `Foo`).
fn item_name(node: &tree_sitter::Node<'_>, source: &str) -> Option<String> {
    let field = if node.kind() == "impl_item" {
        "type"
    } else {
        "name"
    };
    let name_node = node.child_by_field_name(field)?;
    let text = source.get(name_node.start_byte()..name_node.end_byte())?;
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Walk the tree in document order, collecting definitions. Nested
/// definitions are included: the walk recurses into every named child,
/// so methods inside `impl` blocks and classes (and functions nested
/// inside functions) appear after their parent.
fn collect(node: tree_sitter::Node<'_>, source: &str, lines: &[&str], out: &mut Vec<OutlineItem>) {
    if let Some(kind) = item_kind(node.kind()) {
        if let Some(name) = item_name(&node, source) {
            let n = node.start_position().row + 1;
            if let Some(line) = lines.get(n - 1) {
                out.push(OutlineItem {
                    n,
                    hash: hash::format_short_hash16(hash::short_hash_value16_indexed(line, n)),
                    kind,
                    name,
                });
            }
        }
    }
    for i in 0..node.named_child_count() {
        if let Some(child) = node.named_child(i as u32) {
            collect(child, source, lines, out);
        }
    }
}

/// Parse `fc` with `language` and return the definitions plus a warning
/// when the file had syntax errors.
fn outline_items(
    fc: &FileContent,
    language: OutlineLanguage,
) -> Result<(Vec<OutlineItem>, Option<String>), HashlineError> {
    let mut parser = tree_sitter::Parser::new();
    let ts_language = language.tree_sitter();
    parser
        .set_language(&ts_language)
        .map_err(|err| HashlineError::ParseError {
            line: 1,
            message: format!(
                "failed to load the {} tree-sitter grammar: {err:?}",
                language.name()
            ),
        })?;
    let tree = parser
        .parse(fc.normalized.as_bytes(), None)
        .ok_or_else(|| HashlineError::ParseError {
            line: 1,
            message: format!("tree-sitter failed to parse {}", fc.path.display()),
        })?;
    let warning = if tree.root_node().has_error() {
        Some("file has syntax errors; outline covers only the regions that parsed".to_string())
    } else {
        None
    };
    let lines = fc.lines();
    let mut items = Vec::new();
    collect(tree.root_node(), &fc.normalized, &lines, &mut items);
    Ok((items, warning))
}

/// CLI entry point.
pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: OutlineCmd,
) -> Result<(), HashlineError> {
    let fc = FileContent::load(&cmd.file)?;
    check_size(&fc.path, fc.raw.len())?;
    let language = language_for(&fc.path)?;
    let (definitions, warning) = outline_items(&fc, language)?;
    let payload = OutlinePayload {
        file: fc.path.display().to_string(),
        hash: fc.hash.clone(),
        language: language.name().to_string(),
        line_count: fc.len(),
        definitions,
        warning,
    };

    if cmd.json {
        crate::output::write_json_success(ctx, &payload)?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK file={} lang={} definitions={} file_lines={}",
            payload.file,
            payload.language,
            payload.definitions.len(),
            payload.line_count,
        )?;
        if let Some(warning) = &payload.warning {
            writeln!(ctx.stdout(), "WARN {warning}")?;
        }
        for item in &payload.definitions {
            writeln!(
                ctx.stdout(),
                "{}:{} {} {}",
                item.n,
                item.hash,
                item.kind,
                item.name
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{OUTLINE_MAX_BYTES, check_size, run};
    use crate::context::{CommandContext, OutputMode};
    use crate::document::FileContent;

    const RUST_FIXTURE: &str = "\
fn main() {\n\
    println!(\"hi\");\n\
}\n\
\n\
struct Point {\n\
    x: i32,\n\
}\n\
\n\
impl Point {\n\
    fn new(x: i32) -> Self {\n\
        Self { x }\n\
    }\n\
}\n\
\n\
enum Shape {\n\
    Circle,\n\
}\n\
";

    const PYTHON_FIXTURE: &str = "\
@decorator\n\
def greet(name):\n\
    return f\"hi {name}\"\n\
\n\
class Animal:\n\
    def speak(self):\n\
        pass\n\
";

    fn outline(content: &str, ext: &str, json: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("a.{ext}"));
        std::fs::write(&path, content).unwrap();
        let cmd = crate::cli::OutlineCmd { file: path, json };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        run(&mut ctx, cmd).unwrap();
        String::from_utf8(stdout).unwrap()
    }

    fn outline_err(content: &str, ext: &str) -> crate::error::HashlineError {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("a.{ext}"));
        std::fs::write(&path, content).unwrap();
        let cmd = crate::cli::OutlineCmd {
            file: path,
            json: false,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        run(&mut ctx, cmd).unwrap_err()
    }

    #[test]
    fn rust_lists_definitions_in_document_order() {
        let out = outline(RUST_FIXTURE, "rs", false);
        assert!(out.starts_with("OK file="), "{out}");
        assert!(out.contains("lang=rust"), "{out}");
        assert!(out.contains("definitions=5"), "{out}");
        assert!(out.contains("file_lines=17"), "{out}");
        let rows: Vec<&str> = out.lines().skip(1).collect();
        assert_eq!(rows.len(), 5, "{out}");
        assert!(rows[0].ends_with(" fn main"), "{out}");
        assert!(rows[1].ends_with(" struct Point"), "{out}");
        assert!(rows[2].ends_with(" impl Point"), "{out}");
        assert!(rows[3].ends_with(" fn new"), "{out}");
        assert!(rows[4].ends_with(" enum Shape"), "{out}");
        // Rows are `N:hhhh kind name` with the 1-based definition line.
        assert!(rows[0].starts_with("1:"), "{out}");
        assert!(rows[1].starts_with("5:"), "{out}");
        assert!(rows[2].starts_with("9:"), "{out}");
        assert!(rows[3].starts_with("10:"), "{out}");
        assert!(rows[4].starts_with("15:"), "{out}");
    }

    #[test]
    fn rust_outline_hashes_match_read_anchors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, RUST_FIXTURE).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let entries = fc.lines_with_hashes();
        let out = outline(RUST_FIXTURE, "rs", true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let defs = v["definitions"].as_array().unwrap();
        for def in defs {
            let n = def["n"].as_u64().unwrap() as usize;
            let expected = crate::hash::format_short_hash16(entries[n - 1].short_hash16);
            assert_eq!(def["hash"], expected, "line {n}");
        }
        assert_eq!(v["language"], "rust");
        assert_eq!(v["hash"], fc.hash);
    }

    #[test]
    fn python_lists_defs_classes_and_decorated_defs() {
        let out = outline(PYTHON_FIXTURE, "py", false);
        assert!(out.contains("lang=python"), "{out}");
        assert!(out.contains("definitions=3"), "{out}");
        let rows: Vec<&str> = out.lines().skip(1).collect();
        assert_eq!(rows.len(), 3, "{out}");
        assert!(rows[0].ends_with(" def greet"), "{out}");
        assert!(rows[1].ends_with(" class Animal"), "{out}");
        assert!(rows[2].ends_with(" def speak"), "{out}");
        assert!(rows[0].starts_with("2:"), "{out}");
        assert!(rows[1].starts_with("5:"), "{out}");
        assert!(rows[2].starts_with("6:"), "{out}");
    }

    #[test]
    fn python_json_shape() {
        let out = outline(PYTHON_FIXTURE, "py", true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["line_count"], 7);
        assert_eq!(v["definitions"][0]["kind"], "def");
        assert_eq!(v["definitions"][0]["name"], "greet");
        assert_eq!(v["definitions"][1]["kind"], "class");
        assert!(v.get("warning").is_none(), "{out}");
    }

    #[test]
    fn unsupported_language_is_a_hard_error() {
        let err = outline_err("const x = 1;\n", "js");
        assert_eq!(err.kind(), "UNSUPPORTED_LANGUAGE");
        assert!(err.to_string().contains("js"), "{err}");
        assert!(err.hint().is_some(), "{err:?}");
    }

    #[test]
    fn extensionless_file_is_unsupported() {
        let err = outline_err("fn main() {}\n", "");
        assert_eq!(err.kind(), "UNSUPPORTED_LANGUAGE");
    }

    #[test]
    fn empty_file_outlines_to_nothing() {
        let out = outline("", "rs", false);
        assert!(out.contains("definitions=0"), "{out}");
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    #[test]
    fn syntax_error_warns_but_lists_valid_definitions() {
        // `let` at top level is not a Rust item: the parser recovers
        // with an ERROR node, the valid `fn good` is still outlined.
        // The definition count is deliberately not asserted — how much
        // of the broken region tree-sitter recovers is its business.
        let broken = "fn good() {}\nlet x = ;\n";
        let out = outline(broken, "rs", false);
        assert!(out.contains("WARN file has syntax errors"), "{out}");
        assert!(out.contains(" fn good"), "{out}");
    }

    #[test]
    fn oversized_input_is_refused() {
        let err = check_size(std::path::Path::new("big.rs"), OUTLINE_MAX_BYTES + 1).unwrap_err();
        assert!(matches!(
            err,
            crate::error::HashlineError::OutlineInputTooLarge { .. }
        ));
        assert!(check_size(std::path::Path::new("big.rs"), OUTLINE_MAX_BYTES).is_ok());
    }
}
