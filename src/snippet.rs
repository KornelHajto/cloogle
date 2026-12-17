//! The part of a turn shown for a hit: the window of text covering the most query words, with
//! the matches marked.

use std::collections::HashMap;
use std::ops::Range;

use crate::tokenize::{self, Scratch};
use crate::transcript::floor_boundary;

/// What an indexed term stands for in a query: which query word, and how good a match it is
/// (1 for the word itself, less for a prefix extension or a typo).
#[derive(Clone, Copy)]
pub struct Match {
    pub word: usize,
    pub boost: f32,
}

pub struct Snippet {
    pub text: String,
    /// Byte ranges in `text`, sorted, not overlapping.
    pub highlights: Vec<Range<usize>>,
}

/// Context shown before the window's first match, as a share of the width.
const LEAD_SHARE: usize = 6;
/// Each further occurrence of a word the window already covers adds a little.
const REPEAT_BONUS: f32 = 0.1;

/// The `width`-byte window of `text` that best covers the query: the sum over query words of
/// their best match in the window, plus a little per repeat. The earliest window wins ties.
pub fn snippet(text: &str, terms: &HashMap<String, Match>, width: usize) -> Snippet {
    let mut found: Vec<(Range<usize>, Match)> = Vec::new();
    tokenize::for_each_token(text, &mut Scratch::default(), |from, to, _, term| {
        if let Some(&m) = terms.get(term) {
            found.push((from..to, m));
        }
    });
    let lead = width / LEAD_SHARE;
    if found.is_empty() {
        return Snippet { text: text[..floor_boundary(text, width)].to_string(), highlights: Vec::new() };
    }

    // Slide the window over the matches: it starts `lead` bytes before found[i] and holds
    // found[i..j]. Per query word, count its matches in the window by boost, so its best
    // boost is known without rescanning.
    let words = terms.values().map(|m| m.word).max().unwrap_or(0) + 1;
    let mut boosts: Vec<f32> = terms.values().map(|m| m.boost).collect();
    boosts.sort_by(|a, b| b.total_cmp(a));
    boosts.dedup();
    let class = |b: f32| boosts.iter().position(|&x| x == b).expect("boost is listed");
    let mut counts = vec![vec![0u32; boosts.len()]; words];
    let score = |counts: &[Vec<u32>], total: u32| -> f32 {
        let mut s = 0.0;
        let mut present = 0;
        for per_word in counts {
            if let Some(k) = per_word.iter().position(|&c| c > 0) {
                s += boosts[k];
                present += 1;
            }
        }
        s + REPEAT_BONUS * (total - present) as f32
    };
    let (mut best, mut best_score) = (0, f32::MIN);
    let (mut j, mut total) = (0, 0u32);
    for i in 0..found.len() {
        let end = found[i].0.start.saturating_sub(lead) + width;
        while j < found.len() && found[j].0.end <= end {
            counts[found[j].1.word][class(found[j].1.boost)] += 1;
            total += 1;
            j += 1;
        }
        if j > i {
            let s = score(&counts, total);
            if s > best_score {
                (best, best_score) = (i, s);
            }
            counts[found[i].1.word][class(found[i].1.boost)] -= 1;
            total -= 1;
        } else {
            j = i + 1; // a single match wider than the window
        }
    }

    // Start at a word boundary within the lead, so the snippet does not open mid-word.
    let first = found[best].0.start;
    let mut start = floor_boundary(text, first.saturating_sub(lead));
    if start > 0 {
        if let Some(space) = text[start..first].find(char::is_whitespace) {
            start += space + 1;
        }
    }
    let end = floor_boundary(text, start + width);
    let mut inside: Vec<Range<usize>> = found
        .into_iter()
        .map(|(r, _)| r)
        .filter(|r| r.start >= start && r.end <= end)
        .collect();
    // A compound and its parts overlap: keep the outermost.
    inside.sort_by_key(|r| (r.start, std::cmp::Reverse(r.end)));
    let mut highlights: Vec<Range<usize>> = Vec::new();
    for r in inside {
        if highlights.last().is_none_or(|last| r.start >= last.end) {
            highlights.push(r.start - start..r.end - start);
        }
    }
    Snippet { text: text[start..end].to_string(), highlights }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(list: &[(&str, usize, f32)]) -> HashMap<String, Match> {
        list.iter().map(|&(t, word, boost)| (t.to_string(), Match { word, boost })).collect()
    }

    fn marked(s: &Snippet) -> String {
        let mut out = String::new();
        let mut at = 0;
        for r in &s.highlights {
            out += &s.text[at..r.start];
            out += &format!("[{}]", &s.text[r.clone()]);
            at = r.end;
        }
        out + &s.text[at..]
    }

    #[test]
    fn prefers_the_window_with_every_word() {
        let text = format!("{} build build build {} build fails on docker here", "x ".repeat(100), "y ".repeat(100));
        let t = terms(&[("build", 0, 1.0), ("docker", 1, 1.0)]);
        let s = snippet(&text, &t, 60);
        assert!(marked(&s).contains("[build] fails on [docker]"), "{}", marked(&s));
    }

    #[test]
    fn highlights_a_compound_once() {
        let t = terms(&[("load_config.yaml", 0, 1.0), ("load", 1, 1.0), ("config", 2, 1.0)]);
        let s = snippet("reads load_config.yaml first", &t, 100);
        assert_eq!(marked(&s), "reads [load_config.yaml] first");
    }

    #[test]
    fn falls_back_to_the_start_without_matches() {
        let s = snippet("héllo wörld", &terms(&[("zzz", 0, 1.0)]), 3);
        assert_eq!(s.text, "hé");
    }
}
