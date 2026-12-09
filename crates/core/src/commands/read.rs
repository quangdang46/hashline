use std::io::Write;

use crate::cli::ReadCmd;
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash::{format_short_hash, write_short_hash_bytes};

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
            Some(s) if !s.trim().is_empty() => s
                .trim()
                .parse()
                .map_err(|_| invalid(raw.to_string()))?,
            _ => 1,
        };
        let end: usize = match end_s {
            Some(s) if !s.trim().is_empty() => s
                .trim()
                .parse()
                .map_err(|_| invalid(raw.to_string()))?,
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
    let entries = fc.lines_with_hashes();
    // Visible lines exclude the phantom trailing empty segment.
    let total = if fc.trailing_newline && !raw_lines.is_empty() {
        raw_lines.len() - 1
    } else {
        raw_lines.len()
    };
    let (start, end) = parse_read_window(cmd.range.as_deref(), cmd.offset, cmd.limit, total)?;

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
        for (i, entry) in entries.iter().enumerate() {
            let line_no = i + 1;
            if line_no < start || line_no > end {
                continue;
            }
            if entry.content.is_empty() && i == raw_lines.len() - 1 && fc.trailing_newline {
                continue;
            }
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            write!(out, "{{\"content\":")?;
            serde_json::to_writer(&mut *out, &entry.content)?;
            write!(out, ",\"hash\":")?;
            serde_json::to_writer(&mut *out, &format_short_hash(entry.short_hash))?;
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
        let mut hash_buf = [0u8; 2];
        for (i, entry) in entries.iter().enumerate() {
            let line_no = i + 1;
            if line_no < start || line_no > end {
                continue;
            }
            if entry.content.is_empty() && i == raw_lines.len() - 1 && fc.trailing_newline {
                continue;
            }
            write_short_hash_bytes(&mut hash_buf, entry.short_hash);
            let hash_str = unsafe { std::str::from_utf8_unchecked(&hash_buf) };
            writeln!(ctx.stdout(), "{}:{}|{}", line_no, hash_str, entry.content)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_read_window;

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
}
