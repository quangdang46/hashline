use std::io::Write;

use crate::anchor::try_parse_line_anchor;
use crate::cli::VerifyCmd;
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash::short_hash_value16_indexed;

/// `hashline verify <file> N:hhhh ...` — check that anchors from an
/// earlier `read` still point at the same content, before an agent
/// spends a patch on them.
///
/// Text mode: `OK file=<path> checked=<n> ok=<n> stale=<n> missing=<n>`
/// then one row per anchor: `N:hhhh OK`, `N:hhhh STALE actual=zzzz`, or
/// `N:hhhh MISSING`. JSON mode: the same rows as
/// `[{n, hash, status, actual}]`.
///
/// Only the listed lines are hashed (windowed, like `read --range`),
/// never the whole file. A bare `N` anchor is rejected as
/// `InvalidAnchor` — it cannot detect staleness by position alone.
/// When any anchor is stale or missing, the report is still printed
/// in full, then the command fails with `STALE_ANCHOR` (first stale)
/// or `HASH_NOT_FOUND` (first missing) so scripts can gate on the
/// exit code instead of parsing the report.
pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: VerifyCmd,
) -> Result<(), HashlineError> {
    if cmd.anchors.is_empty() {
        return Err(HashlineError::InvalidAnchor {
            anchor: String::new(),
        });
    }
    let fc = FileContent::load(&cmd.file)?;
    let rows = verify_anchors(&fc, &cmd.anchors)?;

    let ok = rows.iter().filter(|r| r.status == "OK").count();
    let stale = rows.iter().filter(|r| r.status == "STALE").count();
    let missing = rows.iter().filter(|r| r.status == "MISSING").count();

    if cmd.json {
        let out = ctx.stdout();
        write!(out, "{{\"file\":")?;
        serde_json::to_writer(&mut *out, &fc.path.display().to_string())?;
        write!(out, ",\"hash\":")?;
        serde_json::to_writer(&mut *out, &fc.hash)?;
        write!(
            out,
            ",\"checked\":{},\"ok\":{},\"stale\":{},\"missing\":{},\"results\":[",
            rows.len(),
            ok,
            stale,
            missing
        )?;
        let mut first = true;
        for row in &rows {
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            write!(out, "{{\"actual\":")?;
            match &row.actual {
                Some(a) => serde_json::to_writer(&mut *out, a)?,
                None => out.write_all(b"null")?,
            }
            write!(out, ",\"hash\":")?;
            serde_json::to_writer(&mut *out, &row.hash)?;
            write!(out, ",\"n\":{},\"status\":", row.line)?;
            serde_json::to_writer(&mut *out, row.status)?;
            out.write_all(b"}")?;
        }
        writeln!(out, "]}}")?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK file={} checked={} ok={} stale={} missing={}",
            crate::output::escape_compact_field(&fc.path.display().to_string()),
            rows.len(),
            ok,
            stale,
            missing
        )?;
        for row in &rows {
            match row.status {
                "STALE" => writeln!(
                    ctx.stdout(),
                    "{}:{} STALE actual={}",
                    row.line,
                    row.hash,
                    row.actual.as_deref().unwrap_or("")
                )?,
                "MISSING" => writeln!(ctx.stdout(), "{}:{} MISSING", row.line, row.hash)?,
                _ => writeln!(ctx.stdout(), "{}:{} OK", row.line, row.hash)?,
            }
        }
    }

    if let Some(row) = rows.iter().find(|r| r.status == "STALE") {
        return Err(HashlineError::StaleAnchor {
            anchor: format!("{}:{}", row.line, row.hash).into(),
            line: row.line,
            expected: row.hash.clone().into(),
            actual: row.actual.clone().unwrap_or_default().into(),
            path: fc.path.display().to_string().into(),
            relocated_suffix: "".into(),
        });
    }
    if let Some(row) = rows.iter().find(|r| r.status == "MISSING") {
        return Err(HashlineError::HashNotFound {
            hash: row.hash.clone(),
            path: fc.path.display().to_string(),
        });
    }
    Ok(())
}

/// One anchor-freshness row: the line number and hash as written, the
/// status (`OK` / `STALE` / `MISSING`), and the actual hash when stale.
#[derive(Clone, Debug)]
pub(crate) struct VerifyRow {
    pub line: usize,
    pub hash: String,
    pub status: &'static str,
    pub actual: Option<String>,
}

/// Pure verify core shared by the CLI and the MCP `verify` tool: check
/// each anchor against the current content, hashing only the listed
/// lines. A bare `N` anchor is rejected as `InvalidAnchor` — it cannot
/// detect staleness by position alone.
pub(crate) fn verify_anchors(
    fc: &FileContent,
    anchors: &[String],
) -> Result<Vec<VerifyRow>, HashlineError> {
    let lines = fc.lines();
    let total = if fc.trailing_newline && !lines.is_empty() {
        lines.len() - 1
    } else {
        lines.len()
    };

    let mut rows: Vec<VerifyRow> = Vec::with_capacity(anchors.len());
    for raw in anchors {
        let Some((zero_based, _short)) = try_parse_line_anchor(raw) else {
            return Err(HashlineError::InvalidAnchor {
                anchor: raw.clone(),
            });
        };
        let line = zero_based + 1;
        let hash = _short.render();
        if line > total {
            rows.push(VerifyRow {
                line,
                hash,
                status: "MISSING",
                actual: None,
            });
            continue;
        }
        let content = lines[line - 1];
        let actual = short_hash_value16_indexed(content, line);
        if _short.matches(actual) {
            rows.push(VerifyRow {
                line,
                hash,
                status: "OK",
                actual: None,
            });
        } else {
            rows.push(VerifyRow {
                line,
                hash,
                status: "STALE",
                actual: Some(_short.render_actual(actual)),
            });
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::context::{CommandContext, OutputMode};

    fn verify(content: &str, anchors: &[&str], json: bool) -> (String, bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        let cmd = crate::cli::VerifyCmd {
            file: path,
            anchors: anchors.iter().map(|s| s.to_string()).collect(),
            json,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let ok = run(&mut ctx, cmd).is_ok();
        (String::from_utf8(stdout).unwrap(), ok)
    }

    fn hh(content: &str, line: usize) -> String {
        crate::hash::format_short_hash(crate::hash::short_hash_value_indexed(content, line))
    }

    fn hh16(content: &str, line: usize) -> String {
        crate::hash::format_short_hash16(crate::hash::short_hash_value16_indexed(content, line))
    }

    #[test]
    fn all_ok_when_anchors_match() {
        let h1 = hh("alpha", 1);
        let h3 = hh("gamma", 3);
        let (out, ok) = verify(
            "alpha\nbeta\ngamma\n",
            &[&format!("1:{h1}"), &format!("3:{h3}")],
            false,
        );
        assert!(ok, "{out}");
        assert!(out.contains("checked=2 ok=2 stale=0 missing=0"), "{out}");
        assert!(out.contains(&format!("1:{h1} OK")), "{out}");
        assert!(out.contains(&format!("3:{h3} OK")), "{out}");
    }

    #[test]
    fn v2_anchor_verifies_and_reports_4_hex_actual() {
        let h2 = hh16("beta", 2);
        let (out, ok) = verify("alpha\nbeta\ngamma\n", &[&format!("2:{h2}")], false);
        assert!(ok, "{out}");
        assert!(out.contains(&format!("2:{h2} OK")), "{out}");
        let wrong = crate::hash::format_short_hash16(
            crate::hash::short_hash_value16_indexed("beta", 2) ^ 0x5555,
        );
        let (out, ok) = verify("alpha\nbeta\ngamma\n", &[&format!("2:{wrong}")], false);
        assert!(!ok, "{out}");
        assert!(
            out.contains(&format!("2:{wrong} STALE actual={h2}")),
            "{out}"
        );
    }

    #[test]
    fn stale_reports_actual_and_fails() {
        let h2 = hh("beta", 2);
        let wrong =
            crate::hash::format_short_hash(crate::hash::short_hash_value_indexed("beta", 2) ^ 0x55);
        let (out, ok) = verify("alpha\nbeta\ngamma\n", &[&format!("2:{wrong}")], false);
        assert!(!ok, "{out}");
        assert!(out.contains("stale=1"), "{out}");
        assert!(
            out.contains(&format!("2:{wrong} STALE actual={h2}")),
            "{out}"
        );
    }

    #[test]
    fn missing_line_reports_missing_and_fails() {
        let (out, ok) = verify("alpha\nbeta\n", &["9:aa"], false);
        assert!(!ok, "{out}");
        assert!(out.contains("missing=1"), "{out}");
        assert!(out.contains("9:aa MISSING"), "{out}");
    }

    #[test]
    fn bare_anchor_is_invalid() {
        let (_out, ok) = verify("alpha\n", &["1"], false);
        assert!(!ok);
    }

    #[test]
    fn json_reports_rows() {
        let h1 = hh("alpha", 1);
        let (out, ok) = verify("alpha\nbeta\n", &[&format!("1:{h1}"), "2:ff"], true);
        assert!(!ok, "{out}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["checked"], 2);
        assert_eq!(v["ok"], 1);
        assert_eq!(v["stale"], 1);
        assert_eq!(v["results"][0]["status"], "OK");
        assert_eq!(v["results"][1]["status"], "STALE");
        assert_eq!(v["results"][1]["n"], 2);
    }
}
