use std::io::Write;

use crate::cli::SearchCmd;
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash::{format_short_hash16, short_hash_value16_indexed, write_short_hash16_bytes};

/// `hashline search <file> <pattern>` — find lines and return their
/// anchors (`N:hhhh`) directly, so an agent never has to `read` a whole
/// file and map grep output back to line numbers by hand.
///
/// Text mode: `OK file=<path> matches=<n> file_lines=<total>` then one
/// `N:hhhh|content` row per match. JSON mode: the same matches as
/// `[{n, hash, content}]` plus the full-file `hash`.
///
/// Matching is a plain substring by default; `--regex` treats the
/// pattern as a Rust regex (invalid regex -> `InvalidPattern`, not a
/// silent empty result). `--ignore-case` folds case. `--limit` caps the
/// number of matches reported.
pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SearchCmd,
) -> Result<(), HashlineError> {
    let fc = FileContent::load(&cmd.file)?;
    let (matches, total) =
        search_matches(&fc, &cmd.pattern, cmd.regex, cmd.ignore_case, cmd.limit)?;

    if cmd.json {
        let out = ctx.stdout();
        write!(out, "{{\"file\":")?;
        serde_json::to_writer(&mut *out, &fc.path.display().to_string())?;
        write!(out, ",\"hash\":")?;
        serde_json::to_writer(&mut *out, &fc.hash)?;
        write!(out, ",\"match_count\":{},\"matches\":[", matches.len())?;
        let mut first = true;
        for (line_no, content, short_hash) in &matches {
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            write!(out, "{{\"content\":")?;
            serde_json::to_writer(&mut *out, content)?;
            write!(out, ",\"hash\":")?;
            serde_json::to_writer(&mut *out, &format_short_hash16(*short_hash))?;
            write!(out, ",\"n\":{}}}", line_no)?;
        }
        writeln!(out, "]}}")?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK file={} matches={} file_lines={}",
            crate::output::escape_compact_field(&fc.path.display().to_string()),
            matches.len(),
            total
        )?;
        let mut hash_buf = [0u8; 4];
        for (line_no, content, short_hash) in &matches {
            write_short_hash16_bytes(&mut hash_buf, *short_hash);
            let hash_str = unsafe { std::str::from_utf8_unchecked(&hash_buf) };
            writeln!(ctx.stdout(), "{}:{}|{}", line_no, hash_str, content)?;
        }
    }
    Ok(())
}

/// Pure search core shared by the CLI and the MCP `search` tool:
/// `(matches, total_visible_lines)`. Matches are `(line_no, content,
/// short_hash16)` borrowed from `fc` — no line is cloned, and a capped
/// `--limit` bounds the result to O(limit).
/// One search hit: line number, line content, and its 16-bit anchor hash.
pub type SearchMatch<'a> = (usize, &'a str, u16);

pub(crate) fn search_matches<'a>(
    fc: &'a FileContent,
    pattern: &str,
    regex: bool,
    ignore_case: bool,
    limit: Option<usize>,
) -> Result<(Vec<SearchMatch<'a>>, usize), HashlineError> {
    let raw_lines = fc.lines();
    let total = if fc.trailing_newline && !raw_lines.is_empty() {
        raw_lines.len() - 1
    } else {
        raw_lines.len()
    };

    let matcher = Matcher::new(pattern, regex, ignore_case)?;
    let limit = limit.unwrap_or(usize::MAX);
    let mut matches: Vec<(usize, &str, u16)> = Vec::new();
    for line_no in 1..=total {
        let Some(content) = raw_lines.get(line_no - 1) else {
            break;
        };
        if matcher.is_match(content) {
            matches.push((
                line_no,
                content,
                short_hash_value16_indexed(content, line_no),
            ));
            if matches.len() >= limit {
                break;
            }
        }
    }
    Ok((matches, total))
}

enum Matcher {
    Substring { needle: String },
    SubstringCi { needle_lower: String },
    Regex(regex::Regex),
}

impl Matcher {
    fn new(pattern: &str, regex: bool, ignore_case: bool) -> Result<Self, HashlineError> {
        if regex {
            let re = regex::RegexBuilder::new(pattern)
                .case_insensitive(ignore_case)
                .build()
                .map_err(|e| HashlineError::InvalidPattern {
                    pattern: pattern.to_string(),
                    message: e.to_string(),
                })?;
            Ok(Matcher::Regex(re))
        } else if ignore_case {
            Ok(Matcher::SubstringCi {
                needle_lower: pattern.to_lowercase(),
            })
        } else {
            Ok(Matcher::Substring {
                needle: pattern.to_string(),
            })
        }
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            // Fast path: no allocation per line.
            Matcher::Substring { needle } => line.contains(needle.as_str()),
            Matcher::SubstringCi { needle_lower } => {
                line.to_lowercase().contains(needle_lower.as_str())
            }
            Matcher::Regex(re) => re.is_match(line),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::context::{CommandContext, OutputMode};

    fn search(
        content: &str,
        pattern: &str,
        regex: bool,
        ignore_case: bool,
        limit: Option<usize>,
        json: bool,
    ) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        let cmd = crate::cli::SearchCmd {
            file: path,
            pattern: pattern.to_string(),
            regex,
            ignore_case,
            limit,
            json,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        run(&mut ctx, cmd).unwrap();
        String::from_utf8(stdout).unwrap()
    }

    #[test]
    fn substring_returns_anchors_for_matches_only() {
        let out = search(
            "alpha\nbeta\ngamma\nbeta two\n",
            "beta",
            false,
            false,
            None,
            false,
        );
        assert!(out.starts_with("OK "), "{out}");
        assert!(out.contains("matches=2"), "{out}");
        assert!(out.contains("2:"), "{out}");
        assert!(out.contains("|beta"), "{out}");
        assert!(out.contains("4:"), "{out}");
        assert!(!out.contains("alpha"), "{out}");
        assert!(!out.contains("gamma"), "{out}");
    }

    #[test]
    fn regex_and_case_insensitive_match() {
        let out = search("Foo bar\nbaz\nFOO\n", "foo", false, true, None, false);
        assert!(out.contains("matches=2"), "{out}");
        let out = search(
            "let x = 1;\nlet y = 2;\nconst z = 3;\n",
            r"let \w+ = \d",
            true,
            false,
            None,
            false,
        );
        assert!(out.contains("matches=2"), "{out}");
    }

    #[test]
    fn limit_caps_matches() {
        let out = search("a\na\na\na\n", "a", false, false, Some(2), false);
        assert!(out.contains("matches=2"), "{out}");
        assert_eq!(out.lines().count(), 3); // header + 2 rows
    }

    #[test]
    fn no_match_is_ok_with_zero() {
        let out = search("alpha\nbeta\n", "zzz", false, false, None, false);
        assert!(out.contains("matches=0"), "{out}");
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn json_returns_n_hash_content() {
        let out = search("alpha\nbeta\ngamma\n", "beta", false, false, None, true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["match_count"], 1);
        let m = &v["matches"][0];
        assert_eq!(m["n"], 2);
        assert_eq!(m["content"], "beta");
        assert_eq!(m["hash"].as_str().unwrap().len(), 4);
    }

    #[test]
    fn invalid_regex_is_an_error_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\n").unwrap();
        let cmd = crate::cli::SearchCmd {
            file: path,
            pattern: "(".to_string(),
            regex: true,
            ignore_case: false,
            limit: None,
            json: false,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let err = run(&mut ctx, cmd).unwrap_err();
        assert!(
            matches!(err, crate::error::HashlineError::InvalidPattern { .. }),
            "{err}"
        );
    }
}
