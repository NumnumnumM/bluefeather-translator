//! Sentence-level Translation Memory (TM) splitting, normalization, fuzzy similarity,
//! match ranking, and LLM system-prompt hint formatting.

use std::collections::HashSet;

/// Common English abbreviations (lowercase, without trailing period) that must not
/// trigger a sentence split when followed by a period.
const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "dr", "prof", "sr", "jr", "st", "vs", "etc", "al", "fig", "eq", "no",
    "nos", "vol", "pp", "ed", "eds", "rev", "est", "approx", "inc", "ltd", "corp", "co", "dept",
    "univ", "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec",
    "mon", "tue", "wed", "thu", "fri", "sat", "sun", "cf", "eg", "ie", "e.g", "i.e", "u.s", "u.k",
    "ph.d", "a.m", "p.m", "et al",
];

/// A Translation Memory match returned for a source sentence.
#[derive(Debug, Clone, PartialEq)]
pub struct TmMatch {
    pub source: String,
    pub target: String,
    pub score: f64,
    pub exact: bool,
    pub hit_count: u32,
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn is_closing_punct(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\'' | ')' | ']' | '}' | '»' | '›' | '”' | '’' | '）' | '】' | '》' | '」' | '』' | '〉'
    )
}

fn is_cjk_sentence_end(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '；')
}

fn is_ascii_sentence_end(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?')
}

/// Extract the lowercase ASCII token immediately preceding byte index `dot_idx`
/// (including internal dots such as `e.g`, `i.e`, `Ph.D`, `U.S`).
fn preceding_abbrev_token(line: &str, dot_idx: usize) -> &str {
    let prefix = &line[..dot_idx];
    let start = prefix
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '.'))
        .map_or(0, |(pos, c)| pos + c.len_utf8());
    &prefix[start..]
}

fn is_abbreviation_before_dot(line: &str, dot_idx: usize) -> bool {
    let token = preceding_abbrev_token(line, dot_idx);
    if token.is_empty() {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    if ABBREVIATIONS.contains(&lower.as_str()) {
        return true;
    }
    // Dotted acronym/initialism like `U.S.A` or `e.g` or single-letter initial like `J.`
    if token.len() == 1 && token.as_bytes()[0].is_ascii_alphabetic() {
        // Avoid treating single-letter sentence endings like "... Plan A. Next" as initials
        // unless followed by another initial or capitalized word? Wait: `J. K. Rowling` / `A. Smith`.
        // Treat single letter preceded by start/whitespace/open-paren as initial when followed by space + letter.
        let before_start = dot_idx.saturating_sub(token.len());
        let prev_ok = before_start == 0
            || line[..before_start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '"' | '“'));
        if prev_ok {
            return true;
        }
    }
    if lower.contains('.') {
        let parts: Vec<&str> = lower.split('.').collect();
        if !parts.is_empty()
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 2 && p.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            return true;
        }
    }
    false
}

fn is_url_or_domain_dot(line: &str, dot_idx: usize) -> bool {
    let prefix = &line[..dot_idx];
    let token_start = prefix
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace())
        .map_or(0, |(pos, c)| pos + c.len_utf8());
    let token_before = &prefix[token_start..];
    let lower = token_before.to_ascii_lowercase();
    if lower.contains("://") || lower.starts_with("www.") || token_before.contains('@') {
        // Inside a URL/email: only treat the dot as sentence-ending if it is followed
        // by end-of-line or whitespace (e.g., `Visit https://example.com. Next`).
        let after = &line[dot_idx + 1..];
        let next_ch = after.chars().next();
        return next_ch.is_some_and(|c| !c.is_whitespace() && !is_closing_punct(c));
    }
    false
}

/// Split `text` into trimmed non-empty sentences, handling English `. ! ? \n` and
/// Chinese `。！？；\n` while preserving abbreviations (`e.g.`, `i.e.`, `Mr.`, `Dr.`),
/// decimal/version numbers (`v2.3.3`, `3.14`), and URLs (`https://example.com/a.html`).
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let n = chars.len();
        let mut seg_start = 0usize;
        let mut i = 0usize;

        while i < n {
            let (byte_idx, ch) = chars[i];

            if is_cjk_sentence_end(ch) {
                // Consume repeated sentence-ending punctuation (e.g. `！？`, `。。`)
                let mut end_i = i;
                while end_i + 1 < n
                    && (is_cjk_sentence_end(chars[end_i + 1].1)
                        || is_ascii_sentence_end(chars[end_i + 1].1))
                {
                    end_i += 1;
                }
                // Attach immediately trailing closing quotes/brackets
                while end_i + 1 < n && is_closing_punct(chars[end_i + 1].1) {
                    end_i += 1;
                }
                let cut_byte = chars[end_i].0 + chars[end_i].1.len_utf8();
                let piece = line[seg_start..cut_byte].trim();
                if !piece.is_empty() {
                    out.push(piece.to_string());
                }
                seg_start = cut_byte;
                i = end_i + 1;
                continue;
            }

            if is_ascii_sentence_end(ch) {
                // Consume repeated ASCII sentence punctuation (`...`, `?!`, `!!`)
                let mut end_i = i;
                while end_i + 1 < n && is_ascii_sentence_end(chars[end_i + 1].1) {
                    end_i += 1;
                }
                let run_len = end_i - i + 1;

                // Determine whether this punctuation actually terminates a sentence
                let should_split = if ch == '.' && run_len == 1 {
                    let prev_char = if i > 0 { Some(chars[i - 1].1) } else { None };
                    let next_char = if end_i + 1 < n {
                        Some(chars[end_i + 1].1)
                    } else {
                        None
                    };

                    // Never split decimals / version numbers (`v2.3.3`, `3.14`) or filenames (`main.rs`)
                    // or URLs (`https://a.b/c.html`) where a non-whitespace non-closing char follows `.`.
                    let attached_next = next_char.is_some_and(|nc| {
                        !nc.is_whitespace() && !is_closing_punct(nc) && !is_cjk_char(nc)
                    });
                    if attached_next
                        || is_url_or_domain_dot(line, byte_idx)
                        || is_abbreviation_before_dot(line, byte_idx)
                        || (prev_char.is_some_and(|pc| pc.is_ascii_digit())
                            && next_char.is_some_and(|nc| nc.is_ascii_digit()))
                    {
                        false
                    } else {
                        // Look past optional closing quotes/brackets
                        let mut look = end_i + 1;
                        while look < n && is_closing_punct(chars[look].1) {
                            look += 1;
                        }
                        look >= n || chars[look].1.is_whitespace() || is_cjk_char(chars[look].1)
                    }
                } else if ch == '.' && run_len >= 2 {
                    // Ellipsis `...`: only split if followed by end-of-line or whitespace + uppercase/CJK
                    let mut look = end_i + 1;
                    while look < n && is_closing_punct(chars[look].1) {
                        look += 1;
                    }
                    if look >= n {
                        true
                    } else if chars[look].1.is_whitespace() {
                        let mut after_ws = look;
                        while after_ws < n && chars[after_ws].1.is_whitespace() {
                            after_ws += 1;
                        }
                        after_ws >= n
                            || chars[after_ws].1.is_uppercase()
                            || is_cjk_char(chars[after_ws].1)
                    } else {
                        false
                    }
                } else {
                    // `!` or `?`: split when followed by end-of-line, closing punct, whitespace, or CJK
                    let mut look = end_i + 1;
                    while look < n && is_closing_punct(chars[look].1) {
                        look += 1;
                    }
                    look >= n || chars[look].1.is_whitespace() || is_cjk_char(chars[look].1)
                };

                if should_split {
                    while end_i + 1 < n && is_closing_punct(chars[end_i + 1].1) {
                        end_i += 1;
                    }
                    let cut_byte = chars[end_i].0 + chars[end_i].1.len_utf8();
                    let piece = line[seg_start..cut_byte].trim();
                    if !piece.is_empty() {
                        out.push(piece.to_string());
                    }
                    seg_start = cut_byte;
                    i = end_i + 1;
                    continue;
                }

                i = end_i + 1;
                continue;
            }

            i += 1;
        }

        if seg_start < line.len() {
            let tail = line[seg_start..].trim();
            if !tail.is_empty() {
                out.push(tail.to_string());
            }
        }
    }
    out
}

/// Normalize a sentence for Translation Memory indexing and matching:
/// trims outer whitespace, collapses internal whitespace runs to single ASCII spaces,
/// and lowercases ASCII characters.
pub fn normalize_for_tm(sentence: &str) -> String {
    let mut out = String::with_capacity(sentence.len());
    let mut prev_space = true;
    for ch in sentence.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn sorted_dice<T: Ord>(a: &mut [T], b: &mut [T]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.sort_unstable();
    b.sort_unstable();
    let mut i = 0usize;
    let mut j = 0usize;
    let mut common = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    (2.0 * common as f64) / ((a.len() + b.len()) as f64)
}

fn ngram_dice_similarity(a: &[char], b: &[char]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a.len() < 2 || b.len() < 2 {
        let mut sa = a.to_vec();
        let mut sb = b.to_vec();
        return sorted_dice(&mut sa, &mut sb);
    }

    let mut a2: Vec<[char; 2]> = a.windows(2).map(|w| [w[0], w[1]]).collect();
    let mut b2: Vec<[char; 2]> = b.windows(2).map(|w| [w[0], w[1]]).collect();
    let dice2 = sorted_dice(&mut a2, &mut b2);

    if a.len() >= 3 && b.len() >= 3 {
        let mut a3: Vec<[char; 3]> = a.windows(3).map(|w| [w[0], w[1], w[2]]).collect();
        let mut b3: Vec<[char; 3]> = b.windows(3).map(|w| [w[0], w[1], w[2]]).collect();
        let dice3 = sorted_dice(&mut a3, &mut b3);
        0.5 * dice2 + 0.5 * dice3
    } else {
        dice2
    }
}

fn levenshtein_similarity(a: &[char], b: &[char]) -> f64 {
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 1.0;
    }
    // Keep worst-case time strictly sub-millisecond even for abnormally long inputs
    if a.len().saturating_mul(b.len()) > 250_000 {
        return ngram_dice_similarity(a, b);
    }

    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let m = short.len();
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];

    for &lc in long {
        curr[0] = prev[0] + 1;
        for (j, &sc) in short.iter().enumerate() {
            let cost = usize::from(lc != sc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[m];
    (1.0 - (dist as f64) / (max_len as f64)).clamp(0.0, 1.0)
}

/// Compute a normalized `0.0..=1.0` similarity score between two sentences by combining
/// character bigram/trigram Dice similarity with normalized Levenshtein similarity.
/// Works accurately and fast for both CJK and Latin scripts.
pub fn similarity_score(a: &str, b: &str) -> f64 {
    let na = normalize_for_tm(a);
    let nb = normalize_for_tm(b);
    if na.is_empty() && nb.is_empty() {
        return 1.0;
    }
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let ca: Vec<char> = na.chars().collect();
    let cb: Vec<char> = nb.chars().collect();
    let ngram = ngram_dice_similarity(&ca, &cb);
    let lev = levenshtein_similarity(&ca, &cb);
    (0.5 * ngram + 0.5 * lev).clamp(0.0, 1.0)
}

/// Find the best exact or fuzzy Translation Memory match among `candidates`
/// (`(source_text, target_text, hit_count)`) meeting `min_score`.
///
/// Uses an exact normalized match fast-path (`score = 1.0, exact = true`) before falling
/// back to fuzzy similarity ranking.
pub fn find_best_tm_match(
    query: &str,
    candidates: &[(String, String, u32)],
    min_score: f64,
) -> Option<TmMatch> {
    let q_norm = normalize_for_tm(query);
    if q_norm.is_empty() || candidates.is_empty() {
        return None;
    }
    let threshold = min_score.clamp(0.0, 1.0);

    // 1. Exact match fast-path (tie-break by highest hit_count)
    let mut best_exact: Option<TmMatch> = None;
    for (src, tgt, hits) in candidates {
        if tgt.trim().is_empty() {
            continue;
        }
        if normalize_for_tm(src) == q_norm {
            let replace = best_exact
                .as_ref()
                .is_none_or(|cur| *hits > cur.hit_count);
            if replace {
                best_exact = Some(TmMatch {
                    source: src.clone(),
                    target: tgt.clone(),
                    score: 1.0,
                    exact: true,
                    hit_count: *hits,
                });
            }
        }
    }
    if best_exact.is_some() {
        return best_exact;
    }

    // 2. Fuzzy similarity scan with conservative length-ratio prefilter
    let q_chars: Vec<char> = q_norm.chars().collect();
    let q_len = q_chars.len();
    let mut best_fuzzy: Option<TmMatch> = None;

    for (src, tgt, hits) in candidates {
        if tgt.trim().is_empty() {
            continue;
        }
        let c_norm = normalize_for_tm(src);
        if c_norm.is_empty() {
            continue;
        }
        let c_chars: Vec<char> = c_norm.chars().collect();
        let c_len = c_chars.len();
        let max_len = q_len.max(c_len) as f64;
        let min_len = q_len.min(c_len) as f64;
        // Conservative lower-bound prune: both Dice and Levenshtein are bounded above by
        // something close to 2*min/(min+max) and min/max; using 0.5 * threshold is guaranteed safe.
        if max_len > 0.0 && (min_len / max_len) < threshold * 0.5 {
            continue;
        }
        let ngram = ngram_dice_similarity(&q_chars, &c_chars);
        let lev = levenshtein_similarity(&q_chars, &c_chars);
        let score = (0.5 * ngram + 0.5 * lev).clamp(0.0, 1.0);
        if score >= threshold {
            let replace = best_fuzzy.as_ref().is_none_or(|cur| {
                score > cur.score + 1e-9
                    || ((score - cur.score).abs() <= 1e-9 && *hits > cur.hit_count)
            });
            if replace {
                best_fuzzy = Some(TmMatch {
                    source: src.clone(),
                    target: tgt.clone(),
                    score,
                    exact: false,
                    hit_count: *hits,
                });
            }
        }
    }

    best_fuzzy
}

fn flatten_hint_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Format up to `max_hints` fuzzy/exact Translation Memory matches into a concise
/// system-prompt reference block so LLMs maintain terminology and style consistency.
pub fn format_tm_prompt_hints(matches: &[TmMatch], max_hints: usize) -> String {
    if matches.is_empty() || max_hints == 0 {
        return String::new();
    }
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for m in matches {
        if lines.len() >= max_hints {
            break;
        }
        let src = flatten_hint_line(&m.source);
        let tgt = flatten_hint_line(&m.target);
        if src.is_empty() || tgt.is_empty() {
            continue;
        }
        let key = normalize_for_tm(&src);
        if !seen.insert(key) {
            continue;
        }
        let pct = (m.score.clamp(0.0, 1.0) * 100.0).round() as u32;
        lines.push(format!("- 原文：{src}\n  参考译文：{tgt}（相似度 {pct}%）"));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "参考翻译记忆（请尽量保持术语与风格一致，仅在语义匹配时参考）：\n{}",
        lines.join("\n")
    )
}

/// Returns `true` when `matches` returned by `HistoryStore::lookup_sentence_tm` qualify
/// for the 0ms exact Translation Memory fast-path:
/// - Either every split sentence in `sentences` has an exact TM hit (`matches.len() == sentences.len()`),
/// - Or a 2–3 sentence segment whose source/target sentence counts differed was stored & matched
///   as a single whole-segment exact hit (`matches.len() == 1`, `exact == true`, normalized text equals `source_text`).
pub fn is_exact_tm_hit(
    source_text: &str,
    sentences: &[String],
    matches: &[(String, TmMatch)],
    has_spans: bool,
) -> bool {
    if sentences.is_empty() || has_spans || matches.is_empty() {
        return false;
    }
    let per_sentence_exact =
        matches.len() == sentences.len() && matches.iter().all(|(_, m)| m.exact);
    let whole_segment_exact = matches.len() == 1
        && matches[0].1.exact
        && normalize_for_tm(&matches[0].0) == normalize_for_tm(source_text);
    per_sentence_exact || whole_segment_exact
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_preserves_abbreviations_versions_and_urls() {
        let input = "See e.g. v2.3.3 for details. Mr. Smith visited https://example.com/docs.html! Is it fast? Dr. Li uses i.e. 3.14 daily.";
        let sents = split_sentences(input);
        assert_eq!(
            sents,
            vec![
                "See e.g. v2.3.3 for details.",
                "Mr. Smith visited https://example.com/docs.html!",
                "Is it fast?",
                "Dr. Li uses i.e. 3.14 daily.",
            ]
        );
    }

    #[test]
    fn split_handles_cjk_and_newlines() {
        let input = "你好，世界！这是第二句。第三句呢？第四句；第五句\n\n第六行";
        let sents = split_sentences(input);
        assert_eq!(
            sents,
            vec![
                "你好，世界！",
                "这是第二句。",
                "第三句呢？",
                "第四句；",
                "第五句",
                "第六行",
            ]
        );
    }

    #[test]
    fn similarity_and_best_match_ranking() {
        assert!((similarity_score("  Hello   World ", "hello world") - 1.0).abs() < 1e-9);
        let cjk_sim = similarity_score(
            "蛋白质磷酸化调控激酶活性。",
            "蛋白质磷酸化调节激酶活性。",
        );
        assert!(cjk_sim > 0.80, "expected high CJK similarity, got {cjk_sim}");
        let unrelated = similarity_score("The cat sat on the mat.", "Quantum computing uses qubits.");
        assert!(unrelated < 0.30, "expected low similarity, got {unrelated}");

        let candidates = vec![
            ("The model runs locally on CPU.".to_string(), "模型在 CPU 上本地运行。".to_string(), 2),
            ("The model runs locally on GPU.".to_string(), "模型在 GPU 上本地运行。".to_string(), 5),
        ];
        let best = find_best_tm_match("The model runs locally on GPU!", &candidates, 0.78)
            .expect("fuzzy hit");
        assert!(!best.exact);
        assert_eq!(best.target, "模型在 GPU 上本地运行。");
        assert!(best.score > 0.85);
    }

    #[test]
    fn split_handles_multibyte_chars_and_unicode_whitespace_before_dot() {
        // Exact user reproducer: 2-byte UTF-8 `»` immediately before `.`
        let spanish = "China destruye mezquitas y considera el islam como una «enfermedad mental».";
        assert_eq!(split_sentences(spanish), vec![spanish]);

        // Multi-byte quotes, accented letters, CJK, emoji, and Unicode spaces (`\u{3000}`, `\u{00A0}`)
        let mixed = "Él dijo «hola». Next “quote”. Café. 日本語. Rocket 🚀. 链接\u{3000}https://example.com/a.html\u{00A0}fin.";
        let sents = split_sentences(mixed);
        assert_eq!(
            sents,
            vec![
                "Él dijo «hola».",
                "Next “quote”.",
                "Café.",
                "日本語.",
                "Rocket 🚀.",
                "链接\u{3000}https://example.com/a.html\u{00A0}fin.",
            ]
        );
    }
}
