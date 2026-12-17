//! The prompt history (`history.jsonl`, next to `projects/`): every prompt typed into Claude
//! Code, kept after session transcripts are cleaned up. The prompts of sessions that no longer
//! have a transcript are indexed on their own, as "prompt only" turns: your side of the
//! conversation, with what you pasted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

use serde::Deserialize;

use crate::transcript::clip;

const TEXT_CAP: usize = 20_000;

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    display: String,
    #[serde(rename = "pastedContents", default)]
    pasted: BTreeMap<String, Paste>,
    project: Option<String>,
    #[serde(rename = "sessionId")]
    session: Option<String>,
    timestamp: Option<u64>,
}

#[derive(Deserialize)]
struct Paste {
    content: Option<String>,
    #[serde(rename = "contentHash")]
    hash: Option<String>,
}

pub struct Prompt {
    pub session: String,
    /// Its place among the session's prompts.
    pub turn: u64,
    pub project: String,
    pub ts: String,
    pub text: String,
}

/// The prompts in `history` of sessions not in `with_transcript`, numbered per session in the
/// order typed. Pasted text comes along: inline, or from `<config>/paste-cache/<hash>.txt` while
/// that file exists. Lines that do not parse are skipped.
pub fn orphan_prompts(history: &[u8], config: &Path, with_transcript: &HashSet<&str>) -> Vec<Prompt> {
    let mut prompts = Vec::new();
    let mut counts: HashMap<String, u64> = HashMap::new();
    for line in history.split(|&b| b == b'\n') {
        let Ok(entry) = serde_json::from_slice::<Entry>(line) else { continue };
        let Some(session) = entry.session else { continue };
        if with_transcript.contains(session.as_str()) {
            continue;
        }
        let count = counts.entry(session.clone()).or_default();
        let turn = *count;
        *count += 1;

        let mut text = format!("USER: {}\n", clip(entry.display.trim(), TEXT_CAP));
        for paste in entry.pasted.values() {
            let content = match (&paste.content, &paste.hash) {
                (Some(content), _) => Some(content.clone()),
                // The hash names a file: only hex digits, so it cannot point elsewhere.
                (None, Some(hash)) if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    std::fs::read_to_string(config.join("paste-cache").join(format!("{hash}.txt"))).ok()
                }
                _ => None,
            };
            if let Some(content) = content.filter(|c| !c.trim().is_empty()) {
                text.push_str(&format!("PASTED: {}\n", clip(content.trim(), TEXT_CAP)));
            }
        }
        prompts.push(Prompt {
            session,
            turn,
            project: entry.project.unwrap_or_default(),
            ts: entry.timestamp.map(iso_utc).unwrap_or_default(),
            text,
        });
    }
    prompts
}

/// Changes when any prompt to index changes: compared to skip re-indexing an unchanged set.
pub fn fingerprint(prompts: &[Prompt]) -> u64 {
    let mut h = DefaultHasher::new();
    for p in prompts {
        (&p.session, p.turn, &p.project, &p.ts, &p.text).hash(&mut h);
    }
    h.finish()
}

/// Milliseconds since the epoch as `2026-08-03T10:22:11Z`, the transcripts' timestamp format.
fn iso_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Days to a civil date: Howard Hinnant's algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(iso_utc(1_784_284_149_283), "2026-07-17T10:29:09Z");
    }

    #[test]
    fn keeps_only_prompts_without_a_transcript_with_their_pastes() {
        let dir = std::env::temp_dir().join(format!("cloogle-history-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("paste-cache")).unwrap();
        std::fs::write(dir.join("paste-cache/ab12.txt"), "cached paste").unwrap();
        let history = concat!(
            r#"{"display":"in a live session","sessionId":"live","timestamp":0}"#, "\n",
            r#"{"display":"first [Pasted text #1]","pastedContents":{"1":{"type":"text","content":"inline paste"}},"project":"/w","sessionId":"gone","timestamp":0}"#, "\n",
            "garbage\n",
            r#"{"display":"second","pastedContents":{"1":{"contentHash":"ab12"},"2":{"contentHash":"../x"}},"sessionId":"gone","timestamp":0}"#, "\n",
        );
        let prompts = orphan_prompts(history.as_bytes(), &dir, &HashSet::from(["live"]));
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].text, "USER: first [Pasted text #1]\nPASTED: inline paste\n");
        assert_eq!((prompts[1].turn, prompts[1].text.as_str()), (1, "USER: second\nPASTED: cached paste\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
