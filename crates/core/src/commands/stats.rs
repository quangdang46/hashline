//! `hashline stats <file> [--json]` — cheap file facts for agents and
//! for the performance envelope (`tests/performance.rs` calls this with
//! `--json` and expects `line_count` under 120ms on a 10k-line file).
//!
//! Text mode: `OK <path>#<hash> lines=<n> bytes=<b> newline=lf|crlf|cr
//! bom=yes|no trailing_newline=yes|no`. JSON mode: the same facts as an
//! object. `bytes` is the on-disk byte length (BOM included); `lines` is
//! the visible line count (a trailing newline does not add a phantom
//! line). No per-line hashing is done — the file hash is the single
//! xxh3 over the normalized text that `FileContent::load` already
//! computes, so this stays a load + a newline count.

use std::io::Write;

use crate::cli::StatsCmd;
use crate::context::CommandContext;
use crate::document::{FileContent, NewlineStyle};
use crate::error::HashlineError;

pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: StatsCmd,
) -> Result<(), HashlineError> {
    let fc = FileContent::load(&cmd.file)?;
    let line_count = fc.len();
    let bytes = fc.raw.len();
    let newline = match fc.newline {
        NewlineStyle::Lf => "lf",
        NewlineStyle::Crlf => "crlf",
        NewlineStyle::Cr => "cr",
    };
    let bom = !fc.bom.is_empty();
    let trailing_newline = fc.trailing_newline;

    if cmd.json {
        let out = ctx.stdout();
        write!(out, "{{")?;
        write!(out, "\"bom\":{}", if bom { "true" } else { "false" })?;
        write!(out, ",\"bytes\":{}", bytes)?;
        write!(out, ",\"file\":")?;
        serde_json::to_writer(&mut *out, &fc.path.display().to_string())?;
        write!(out, ",\"hash\":")?;
        serde_json::to_writer(&mut *out, &fc.hash)?;
        write!(out, ",\"line_count\":{}", line_count)?;
        write!(out, ",\"newline\":")?;
        serde_json::to_writer(&mut *out, newline)?;
        write!(
            out,
            ",\"trailing_newline\":{}}}\n",
            if trailing_newline { "true" } else { "false" }
        )?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK {}#{} lines={} bytes={} newline={} bom={} trailing_newline={}",
            fc.path.display(),
            fc.hash,
            line_count,
            bytes,
            newline,
            if bom { "yes" } else { "no" },
            if trailing_newline { "yes" } else { "no" },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::context::{CommandContext, OutputMode};

    fn stats(content: &str, json: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        let cmd = crate::cli::StatsCmd {
            file: path,
            json,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        run(&mut ctx, cmd).unwrap();
        String::from_utf8(stdout).unwrap()
    }

    #[test]
    fn text_reports_counts() {
        let out = stats("alpha\nbeta\ngamma\n", false);
        assert!(out.starts_with("OK "), "{out}");
        assert!(out.contains("lines=3"), "{out}");
        assert!(out.contains("bytes=17"), "{out}");
        assert!(out.contains("newline=lf"), "{out}");
        assert!(out.contains("bom=no"), "{out}");
        assert!(out.contains("trailing_newline=yes"), "{out}");
    }

    #[test]
    fn json_reports_line_count_and_facts() {
        let out = stats("alpha\nbeta", true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["line_count"], 2);
        assert_eq!(v["bytes"], 10);
        assert_eq!(v["newline"], "lf");
        assert_eq!(v["bom"], false);
        assert_eq!(v["trailing_newline"], false);
    }

    #[test]
    fn crlf_and_bom_are_reported() {
        let out = stats("\u{FEFF}alpha\r\nbeta\r\n", true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["line_count"], 2);
        assert_eq!(v["newline"], "crlf");
        assert_eq!(v["bom"], true);
        assert_eq!(v["trailing_newline"], true);
    }

    #[test]
    fn empty_file_is_zero_lines() {
        let out = stats("", true);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["line_count"], 0);
        assert_eq!(v["bytes"], 0);
    }
}
