use std::io::Write;

use crate::cli::ReadCmd;
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash::{format_short_hash16, short_hash_value16_indexed, write_short_hash16_bytes};

/// Parse the requested line window for `read`.
///
/// Returns `(start, end)` — 1-based, inclusive — over `total` visible
/// lines (the phantom trailing empty segment of a newline-terminated
/// file is not a visible line). `(1, 0)` means "empty file, no lines".
///
/// Precedence: `--range` wins over `--offset`/`--limit`.
/// `--range` accepts `START..END`, `START.=END` (patch-range spelling),
/// a single `N`, or an open end (`10..` / `..20`).
pub fn parse_read_window(
    range: Option<&str>,
    offset: Option<usize>,
    limit: Option<usize>,
    total: usize,
) -> Result<(usize, usize), HashlineError> {
    if total == 0 {
        return Ok((1, 0));
    }
    let invalid = |raw: String| HashlineError::InvalidRange { range: raw };
    if let Some(raw) = range {
        let raw = raw.trim();
        let (start_s, end_s) = raw
            .split_once("..")
            .or_else(|| raw.split_once(".="))
            .map(|(a, b)| (Some(a), Some(b)))
            .unwrap_or((Some(raw), None));
        let start: usize = match start_s {
            Some(s) if !s.trim().is_empty() => {
                s.trim().parse().map_err(|_| invalid(raw.to_string()))?
            }
            _ => 1,
        };
        let end: usize = match end_s {
            Some(s) if !s.trim().is_empty() => {
                s.trim().parse().map_err(|_| invalid(raw.to_string()))?
            }
            Some(_) => total,
            None => start,
        };
        if start == 0 || end == 0 || start > end || start > total {
            return Err(invalid(raw.to_string()));
        }
        return Ok((start, end.min(total)));
    }
    let start = offset.unwrap_or(1);
    if start == 0 || start > total {
        return Err(invalid(format!("offset {start}")));
    }
    if let Some(0) = limit {
        return Err(invalid("limit 0".to_string()));
    }
    let end = match limit {
        Some(n) => start.saturating_add(n).saturating_sub(1).min(total),
        None => total,
    };
    Ok((start, end))
}

pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: ReadCmd,
) -> Result<(), HashlineError> {
    let fc = FileContent::load(&cmd.file)?;
    let raw_lines = fc.lines();
    // Visible lines exclude the phantom trailing empty segment.
    let total = if fc.trailing_newline && !raw_lines.is_empty() {
        raw_lines.len() - 1
    } else {
        raw_lines.len()
    };
    let (start, end) = parse_read_window(cmd.range.as_deref(), cmd.offset, cmd.limit, total)?;

    // Speed: hash only the lines we will emit, directly over the
    // `&str` slices from `fc.lines()` — no `lines_with_hashes()` call,
    // which clones every line into a `String` and hashes the whole file
    // even for `--range 10..20` on a 500k-line file. For a full read the
    // output is bit-for-bit identical to the old path (same hash fn,
    // same line numbers, same phantom-line skip); for a ranged read the
    // hashing/allocation cost is O(window) instead of O(file).
    // `raw_lines` borrows `fc.normalized`, so the slices stay valid
    // for the whole output loop.
    let window: Vec<(usize, &str, u16)> = (start..=end)
        .filter_map(|line_no| {
            raw_lines.get(line_no - 1).map(|content| {
                (
                    line_no,
                    *content,
                    short_hash_value16_indexed(content, line_no),
                )
            })
        })
        .collect();

    if cmd.json {
        // Stream the JSON document piecewise instead of materializing a
        // Vec<serde_json::Value> per line — on a 500k-line file the Value
        // tree alone cost ~1GB of peak RSS. serde_json's default Map is a
        // BTreeMap, so keys serialize in sorted order; the byte layout below
        // (hash, lines, path / content, hash, n) matches `to_string` of the
        // equivalent `json!` object exactly.
        let out = ctx.stdout();
        write!(out, "{{\"hash\":")?;
        serde_json::to_writer(&mut *out, &fc.hash)?;
        write!(out, ",\"lines\":[")?;
        let mut first = true;
        for (line_no, content, short_hash) in &window {
            if content.is_empty() && *line_no == raw_lines.len() && fc.trailing_newline {
                continue;
            }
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
        write!(out, "],\"path\":")?;
        serde_json::to_writer(&mut *out, &fc.path.display().to_string())?;
        writeln!(out, "}}")?;
    } else {
        writeln!(
            ctx.stdout(),
            "[{}#{}]",
            crate::output::escape_compact_field(&fc.path.display().to_string()),
            fc.hash
        )?;
        let mut hash_buf = [0u8; 4];
        for (line_no, content, short_hash) in &window {
            if content.is_empty() && *line_no == raw_lines.len() && fc.trailing_newline {
                continue;
            }
            write_short_hash16_bytes(&mut hash_buf, *short_hash);
            let hash_str = unsafe { std::str::from_utf8_unchecked(&hash_buf) };
            writeln!(ctx.stdout(), "{}:{}|{}", line_no, hash_str, content)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_read_window;
    use crate::context::{CommandContext, OutputMode};

    fn run_read(
        content: &str,
        range: Option<&str>,
        offset: Option<usize>,
        limit: Option<usize>,
        json: bool,
    ) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        run_read_path(&path, range, offset, limit, json)
    }

    fn run_read_path(
        path: &std::path::Path,
        range: Option<&str>,
        offset: Option<usize>,
        limit: Option<usize>,
        json: bool,
    ) -> String {
        let cmd = crate::cli::ReadCmd {
            file: path.to_path_buf(),
            json,
            no_cache: false,
            range: range.map(|s| s.to_string()),
            offset,
            limit,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        super::run(&mut ctx, cmd).unwrap();
        String::from_utf8(stdout).unwrap()
    }

    #[test]
    fn window_defaults_to_whole_file() {
        assert_eq!(parse_read_window(None, None, None, 10).unwrap(), (1, 10));
    }

    #[test]
    fn window_range_inclusive() {
        assert_eq!(
            parse_read_window(Some("3..5"), None, None, 10).unwrap(),
            (3, 5)
        );
        assert_eq!(
            parse_read_window(Some("3.=5"), None, None, 10).unwrap(),
            (3, 5)
        );
    }

    #[test]
    fn window_single_line_range() {
        assert_eq!(
            parse_read_window(Some("4"), None, None, 10).unwrap(),
            (4, 4)
        );
    }

    #[test]
    fn window_open_ended_range_clamps_to_eof() {
        assert_eq!(
            parse_read_window(Some("8.."), None, None, 10).unwrap(),
            (8, 10)
        );
        assert_eq!(
            parse_read_window(Some("..3"), None, None, 10).unwrap(),
            (1, 3)
        );
    }

    #[test]
    fn window_offset_and_limit() {
        assert_eq!(
            parse_read_window(None, Some(3), Some(2), 10).unwrap(),
            (3, 4)
        );
        assert_eq!(
            parse_read_window(None, Some(9), Some(99), 10).unwrap(),
            (9, 10)
        );
    }

    #[test]
    fn window_range_wins_over_offset_limit() {
        assert_eq!(
            parse_read_window(Some("2..3"), Some(9), Some(1), 10).unwrap(),
            (2, 3)
        );
    }

    #[test]
    fn window_rejects_reversed_zero_and_beyond_eof() {
        assert!(parse_read_window(Some("5..3"), None, None, 10).is_err());
        assert!(parse_read_window(Some("0..3"), None, None, 10).is_err());
        assert!(parse_read_window(Some("11..12"), None, None, 10).is_err());
        assert!(parse_read_window(Some("abc"), None, None, 10).is_err());
        assert!(parse_read_window(None, Some(0), None, 10).is_err());
        assert!(parse_read_window(None, Some(11), None, 10).is_err());
        assert!(parse_read_window(None, None, Some(0), 10).is_err());
    }

    #[test]
    fn window_empty_file() {
        assert_eq!(parse_read_window(None, None, None, 0).unwrap(), (1, 0));
        assert_eq!(
            parse_read_window(Some("1..5"), None, None, 0).unwrap(),
            (1, 0)
        );
    }

    #[test]
    fn ranged_read_emits_only_window_with_original_numbers_and_hashes() {
        // Windowed hashing must agree with a full read: same line
        // numbers, same hashes, no phantom trailing line.
        let content = "alpha\nbeta\ngamma\ndelta\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        let full = run_read_path(&path, None, None, None, false);
        let ranged = run_read_path(&path, Some("2..3"), None, None, false);
        let full_lines: Vec<&str> = full.lines().collect();
        assert_eq!(full_lines[0], ranged.lines().next().unwrap()); // same header
        assert_eq!(ranged.lines().count(), 3); // header + 2 lines
        assert!(ranged.contains("2:"), "{ranged}");
        assert!(ranged.contains("|beta"), "{ranged}");
        assert!(ranged.contains("3:"), "{ranged}");
        assert!(ranged.contains("|gamma"), "{ranged}");
        // Hashes match the full read's rows for the same lines.
        for row in ranged.lines().skip(1) {
            assert!(full.contains(row), "ranged row not in full read: {row}");
        }
    }

    #[test]
    fn ranged_read_json_keeps_original_n_and_hash() {
        let content = "alpha\nbeta\ngamma\n";
        let out = run_read(content, Some("2"), None, None, true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let lines = v["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["n"], 2);
        assert_eq!(lines[0]["content"], "beta");
        assert_eq!(lines[0]["hash"].as_str().unwrap().len(), 2);
    }
}
