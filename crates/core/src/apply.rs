//! Boundary echo repair helpers for hashline replacement edits.
//!
//! Detects common LLM mistakes in `SWAP A..B:` replacement ranges:
//! - Boundary echoes (payload restates unchanged lines at range edges)
//! - Duplicate prefixes/suffixes
//! - Dropped structural closers
//!   All repairs emit warnings but never fail — conservative by default.

/// Check if a line is a structural closer (braces, parens, end keyword).
pub fn is_structural_closer(trimmed: &str) -> bool {
    trimmed == "}"
        || trimmed == "});"
        || trimmed == "},"
        || trimmed == ")"
        || trimmed == "]);"
        || trimmed == "])"
        || trimmed == "]"
        || trimmed == "end"
}

/// Number of visible lines in a slice that may carry a phantom trailing
/// empty entry — the segment `split('\n')` yields after the final newline.
/// It is not a real line, so boundary probes must not read it as "the line
/// below the range" (a payload ending in "" would false-positive as a
/// boundary echo).
fn visible_len(total_len: usize, last_is_empty: bool) -> usize {
    if total_len > 0 && last_is_empty {
        total_len - 1
    } else {
        total_len
    }
}

/// Shared core of the boundary checks below. `line_at` maps a 1-indexed
/// original line number to its content (`None` past the end); `len` is the
/// raw slice length (phantom trailing entry included) and `visible`
/// excludes the phantom. The two public variants differ only in how they
/// feed lines in — `&[LineEntry]` for the normal path, `&[&str]` for the
/// stream path — so warning text and repair decisions are identical by
/// construction.
fn detect_boundary_issues_with<F>(
    payload: &[String],
    start_line: usize,
    end_line: usize,
    line_at: F,
    len: usize,
    visible: usize,
) -> Vec<String>
where
    F: Fn(usize) -> Option<&str>,
{
    let mut warnings = Vec::new();
    if payload.is_empty() || len == 0 {
        return warnings;
    }

    // Check for boundary echo: payload's first line matches content just above range
    if start_line > 1
        && start_line <= len
        && line_at(start_line - 1).is_some_and(|above| payload[0] == above)
    {
        warnings.push(
            "Boundary echo detected: first payload line duplicates the line above the range. \
             Use SWAP on the range whose content actually changes."
                .to_string(),
        );
    }

    // Check for boundary echo: payload's last line matches content just below range
    if end_line < visible
        && line_at(end_line + 1)
            .is_some_and(|below| payload.last().is_some_and(|p| p == below))
    {
        warnings.push(
            "Boundary echo detected: last payload line duplicates the line below the range. \
             Use SWAP on the range whose content actually changes."
                .to_string(),
        );
    }

    // Check for dropped suffix closers: range deletes structural closers
    // that the payload doesn't restate.
    let payload_has_closer = payload.iter().any(|l| is_structural_closer(l.trim()));
    if !payload_has_closer {
        let mut deleted_closers = 0;
        for i in start_line..=end_line.min(visible) {
            if line_at(i).is_some_and(|content| is_structural_closer(content.trim())) {
                deleted_closers += 1;
            }
        }
        if deleted_closers > 0 {
            warnings.push(format!(
                "Dropped closers: the range deleted {deleted_closers} structural closer(s) \
                 but the payload does not restate them. Consider widening the SWAP body \
                 or narrowing the range.",
            ));
        }
    }

    warnings
}

/// Given a replacement payload (lines to insert) and the range it replaces
/// (`start_line` and `end_line`, 1-indexed), detect and report any boundary issues.
///
/// Returns warnings describing detected issues. Does NOT modify the payload.
pub fn detect_boundary_issues(
    payload: &[String],
    start_line: usize,
    end_line: usize,
    entries: &[crate::document::LineEntry],
) -> Vec<String> {
    let len = entries.len();
    let visible = visible_len(len, entries.last().is_some_and(|e| e.content.is_empty()));
    let line_at = |i: usize| {
        i.checked_sub(1)
            .and_then(|j| entries.get(j))
            .map(|e| e.content.as_str())
    };
    detect_boundary_issues_with(payload, start_line, end_line, line_at, len, visible)
}

/// Lines-based variant of [`detect_boundary_issues`] for the stream path:
/// `lines` is the file's normalized lines exactly as `FileContent::lines`
/// returns them (phantom trailing entry included). Decisions match the
/// normal path exactly because both go through the same core.
pub fn detect_boundary_issues_lines(
    payload: &[String],
    start_line: usize,
    end_line: usize,
    lines: &[&str],
) -> Vec<String> {
    let len = lines.len();
    let visible = visible_len(len, lines.last().is_some_and(|l| l.is_empty()));
    let line_at = |i: usize| i.checked_sub(1).and_then(|j| lines.get(j).copied());
    detect_boundary_issues_with(payload, start_line, end_line, line_at, len, visible)
}

/// Shared core of the boundary-echo repair below; see
/// [`detect_boundary_issues_with`] for the `line_at` / `len` / `visible`
/// contract.
fn repair_boundary_echo_with<F>(
    payload: &[String],
    start_line: usize,
    end_line: usize,
    line_at: F,
    len: usize,
    visible: usize,
) -> Option<(Vec<String>, String)>
where
    F: Fn(usize) -> Option<&str>,
{
    if payload.is_empty() || len == 0 {
        return None;
    }

    // Detect leading edge duplicate (payload[0] == line above range).
    let leading = if start_line > 1
        && start_line <= len
        && line_at(start_line - 1).is_some_and(|above| payload[0] == above)
    {
        1
    } else {
        0
    };

    // Detect trailing edge duplicate (payload.last == line below range).
    let trailing = if end_line < visible
        && line_at(end_line + 1)
            .is_some_and(|below| payload.last().is_some_and(|p| p == below))
    {
        1
    } else {
        0
    };

    // Two-sided echo: drop both edges.
    if leading > 0 && trailing > 0 && leading + trailing < payload.len() {
        let repaired: Vec<String> = payload[leading..payload.len() - trailing].to_vec();
        let warning = format!(
            "Auto-repaired a boundary echo at line {start_line}: dropped {} leading and {} trailing \
             payload line(s) identical to the surviving lines outside the range. Issue the payload \
             as the final content for the range only.",
            leading, trailing
        );
        return Some((repaired, warning));
    }

    // Single-sided echo on a structural closer (no parser needed — the closer
    // is proven by exact text equality and is delimiter-neutral).
    if leading > 0
        && trailing == 0
        && leading < payload.len()
        && is_structural_closer(payload[0].trim())
    {
        let repaired: Vec<String> = payload[1..].to_vec();
        let warning = format!(
            "Auto-repaired a boundary echo at line {start_line}: dropped 1 leading payload line \
             identical to the surviving structural closer above the range."
        );
        return Some((repaired, warning));
    }
    if trailing > 0
        && leading == 0
        && trailing < payload.len()
        && is_structural_closer(payload[payload.len() - 1].trim())
    {
        let repaired: Vec<String> = payload[..payload.len() - trailing].to_vec();
        let warning = format!(
            "Auto-repaired a boundary echo at line {start_line}: dropped 1 trailing payload line \
             identical to the surviving structural closer below the range."
        );
        return Some((repaired, warning));
    }

    None
}

/// Conservative boundary-echo REPAIR (Phase 7).
///
/// Upgrades the boundary-echo *warning* into an actual *repair* when the
/// evidence is exact-text equality — no parser, no delimiter arithmetic:
///
/// 1. **Two-sided echo**: the payload's first line exactly equals the surviving
///    line just above the range AND its last line exactly equals the surviving
///    line just below. The model restated unchanged wrapper lines on both
///    sides; drop both edges. Only when `leading + trailing < payload.len()`
///    (the payload still has real content) — otherwise it's ambiguous.
/// 2. **Single-sided echo on a structural closer**: the payload's edge is a
///    pure closing delimiter (`}`, `)` etc.) that exactly equals the surviving
///    boundary line, and the payload is long enough to be the widened range's
///    full content. Dropping a single structural closer is safe by text proof.
///
/// Returns the repaired payload plus a warning describing the repair, or
/// `None` when no safe repair applies.
pub fn repair_boundary_echo(
    payload: &[String],
    start_line: usize,
    end_line: usize,
    entries: &[crate::document::LineEntry],
) -> Option<(Vec<String>, String)> {
    let len = entries.len();
    let visible = visible_len(len, entries.last().is_some_and(|e| e.content.is_empty()));
    let line_at = |i: usize| {
        i.checked_sub(1)
            .and_then(|j| entries.get(j))
            .map(|e| e.content.as_str())
    };
    repair_boundary_echo_with(payload, start_line, end_line, line_at, len, visible)
}

/// Lines-based variant of [`repair_boundary_echo`] for the stream path:
/// `lines` is the file's normalized lines exactly as `FileContent::lines`
/// returns them (phantom trailing entry included). Decisions match the
/// normal path exactly because both go through the same core.
pub fn repair_boundary_echo_lines(
    payload: &[String],
    start_line: usize,
    end_line: usize,
    lines: &[&str],
) -> Option<(Vec<String>, String)> {
    let len = lines.len();
    let visible = visible_len(len, lines.last().is_some_and(|l| l.is_empty()));
    let line_at = |i: usize| i.checked_sub(1).and_then(|j| lines.get(j).copied());
    repair_boundary_echo_with(payload, start_line, end_line, line_at, len, visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::LineEntry;

    fn make_entry(content: &str) -> LineEntry {
        LineEntry {
            content: content.to_string(),
            short_hash: 0,
            short_hash16: 0,
        }
    }

    #[test]
    fn test_is_structural_closer() {
        assert!(is_structural_closer("}"));
        assert!(is_structural_closer("});"));
        assert!(is_structural_closer("end"));
        assert!(!is_structural_closer("fn main() {"));
        assert!(!is_structural_closer("    let x = 1;"));
    }

    #[test]
    fn test_detect_boundary_echo_no_issues() {
        let payload = vec!["fn new_func() {".to_string(), "    let x = 1;".to_string()];
        let entries = vec![make_entry("fn old_func() {"), make_entry("    let x = 2;")];
        let warnings = detect_boundary_issues(&payload, 1, 1, &entries);
        assert!(warnings.is_empty());
    }

    // ---- repair_boundary_echo (Phase 7) ----

    #[test]
    fn test_repair_two_sided_echo() {
        // Payload restates the line above AND below the range → drop both edges.
        let payload = vec![
            "fn old() {".to_string(),
            "    let x = 1;".to_string(),
            "}".to_string(),
        ];
        // Range is line 2 (only `    let x = 2;`); line 1 above and line 3 below survive.
        let entries = vec![
            make_entry("fn old() {"),
            make_entry("    let x = 2;"),
            make_entry("}"),
        ];
        let (repaired, warning) =
            repair_boundary_echo(&payload, 2, 2, &entries).expect("should repair two-sided echo");
        assert_eq!(repaired, vec!["    let x = 1;".to_string()]);
        assert!(warning.contains("Auto-repaired"));
    }

    #[test]
    fn test_repair_single_sided_closer_echo() {
        // Payload's last line is a structural closer duplicating the line below
        // the range → drop it.
        let payload = vec!["    let x = 1;".to_string(), "}".to_string()];
        let entries = vec![make_entry("fn old() {"), make_entry("}")];
        let (repaired, warning) =
            repair_boundary_echo(&payload, 1, 1, &entries).expect("should repair closer echo");
        assert_eq!(repaired, vec!["    let x = 1;".to_string()]);
        assert!(warning.contains("Auto-repaired"));
    }

    #[test]
    fn test_repair_no_false_positive_on_intentional_duplicate() {
        // A payload that fully duplicates the boundary (leading + trailing ==
        // payload len) is ambiguous → no repair.
        let payload = vec!["same".to_string(), "same".to_string()];
        let entries = vec![make_entry("same"), make_entry("same")];
        assert!(repair_boundary_echo(&payload, 1, 1, &entries).is_none());
    }

    #[test]
    fn test_detect_boundary_echo_leading() {
        let payload = vec!["fn old_func() {".to_string(), "    let x = 2;".to_string()];
        let entries = vec![make_entry("fn old_func() {"), make_entry("    let x = 2;")];
        let warnings = detect_boundary_issues(&payload, 2, 2, &entries);
        // First payload line \'fn old_func() {\' matches line above (line 1)
        assert!(warnings.iter().any(|w| w.contains("Boundary echo")));
    }

    #[test]
    fn test_detect_dropped_closers() {
        // Range 1..=3 includes the closing brace, but payload doesn't restate it
        let payload = vec!["    let x = 1;".to_string()];
        let entries = vec![
            make_entry("fn test() {"),
            make_entry("    let x = 1;"),
            make_entry("}"),
        ];
        let warnings = detect_boundary_issues(&payload, 1, 3, &entries);
        assert!(warnings.iter().any(|w| w.contains("Dropped closers")));
    }

    #[test]
    fn test_no_false_positive_boundary_echo() {
        let payload = vec!["different content".to_string()];
        let entries = vec![make_entry("same line")];
        let warnings = detect_boundary_issues(&payload, 2, 2, &entries);
        assert!(warnings.is_empty());
    }

    #[test]
    fn test_lines_variants_match_entries_variants() {
        // The lines-based variants must agree with the entries-based ones on
        // identical content, including the phantom trailing entry.
        let payload = vec![
            "fn old() {".to_string(),
            "    let x = 1;".to_string(),
            "}".to_string(),
        ];
        let entries = vec![
            make_entry("fn old() {"),
            make_entry("    let x = 2;"),
            make_entry("}"),
        ];
        let lines: Vec<&str> = vec!["fn old() {", "    let x = 2;", "}", ""];
        assert_eq!(
            detect_boundary_issues(&payload, 2, 2, &entries),
            detect_boundary_issues_lines(&payload, 2, 2, &lines)
        );
        assert_eq!(
            repair_boundary_echo(&payload, 2, 2, &entries),
            repair_boundary_echo_lines(&payload, 2, 2, &lines)
        );
        // No phantom: a file without a trailing newline.
        let lines_no_phantom: Vec<&str> = vec!["fn old() {", "    let x = 2;", "}"];
        assert_eq!(
            detect_boundary_issues_lines(&payload, 2, 2, &lines_no_phantom),
            detect_boundary_issues(&payload, 2, 2, &entries)
        );
        assert_eq!(
            repair_boundary_echo_lines(&payload, 2, 2, &lines_no_phantom),
            repair_boundary_echo(&payload, 2, 2, &entries)
        );
    }
}
