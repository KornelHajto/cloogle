//! The filters that can be written inside a query, next to its words:
//!
//! - `file:auth.rs`, `branch:feat/login`, `tool:bash`, `pr:123` keep the turns that touched
//!   that file, ran on that branch, called that tool, or belong to a session linked to that
//!   pull request;
//! - `after:7d` and `before:2026-11-03` keep the turns of that time (`since:` and `until:` are
//!   the same);
//! - `-word` drops the turns that have the word.
//!
//! Anything else is a word to search for, also when it has a colon (`std::fs`, a URL).

use crate::index::{Filters, Result};
use crate::time;

#[derive(Default)]
pub struct Parsed {
    /// The query without its filters.
    pub words: String,
    pub filters: Filters,
    pub since: Option<u64>,
}

pub fn parse(input: &str, now: u64) -> Result<Parsed> {
    let mut parsed = Parsed::default();
    let mut words: Vec<&str> = Vec::new();
    let when = |key: &str, value: &str| {
        time::since(value, now).ok_or_else(|| format!("bad {key}:{value}: use 12h, 7d, 2w or 2026-11-03"))
    };
    for token in input.split_whitespace() {
        let filter = token.split_once(':').filter(|(_, value)| !value.is_empty());
        let f = &mut parsed.filters;
        match filter.map(|(key, value)| (key.to_ascii_lowercase(), value)) {
            Some((key, value)) if key == "file" => f.file.push(value.to_string()),
            Some((key, value)) if key == "branch" => f.branch.push(value.to_string()),
            Some((key, value)) if key == "tool" => f.tool.push(value.to_string()),
            Some((key, value)) if key == "pr" => f.pr.push(value.trim_start_matches('#').to_string()),
            Some((key, value)) if key == "after" || key == "since" => parsed.since = Some(when(&key, value)?),
            Some((key, value)) if key == "before" || key == "until" => f.until = Some(when(&key, value)?),
            _ => match token.strip_prefix('-') {
                // `--flag` and a lone `-` are words to search for.
                Some(word) if word.starts_with(char::is_alphanumeric) => f.not.push(word.to_string()),
                _ => words.push(token),
            },
        }
    }
    parsed.words = words.join(" ");
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_filters_from_words() -> Result<()> {
        let now = 1_784_284_149;
        let p = parse("login bug file:src/auth.rs Branch:feat/x tool:bash pr:#12 -flaky after:7d before:2026-07-17", now)?;
        assert_eq!(p.words, "login bug");
        assert_eq!(p.filters.file, ["src/auth.rs"]);
        assert_eq!(p.filters.branch, ["feat/x"]);
        assert_eq!(p.filters.tool, ["bash"]);
        assert_eq!(p.filters.pr, ["12"]);
        assert_eq!(p.filters.not, ["flaky"]);
        assert_eq!(p.since, Some(now - 7 * 86_400));
        assert_eq!(p.filters.until, Some(1_784_246_400));
        Ok(())
    }

    #[test]
    fn leaves_other_colons_and_dashes_as_words() -> Result<()> {
        let p = parse("std::fs https://example.com error: --no-verify - file:", 0)?;
        assert_eq!(p.words, "std::fs https://example.com error: --no-verify - file:");
        assert!(p.filters.file.is_empty() && p.filters.not.is_empty());
        assert!(parse("after:soon", 0).is_err());
        Ok(())
    }
}
