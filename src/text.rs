//! Transcript cleanup: filler-word removal and custom-word correction.
//! Ported from T3 Code's fillerWords.ts / customWords.ts.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::config::CustomWord;

const UNIVERSAL_FILLERS: &[&str] =
    &["uh", "uhm", "umm", "uhh", "uhhh", "ehh", "ehm", "ahm", "hmm", "hm", "mmm", "хм", "ммм"];

fn language_fillers(base: &str) -> &'static [&'static str] {
    match base {
        "en" => &["um", "ah", "eh"],
        "de" => &["äh", "ähm"],
        "fr" => &["euh"],
        "pl" => &["yyy", "eee", "yyyy"],
        _ => &[],
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

static MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\S\r\n]{2,}").unwrap());
static SPACE_AROUND_NEWLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\S\r\n]*([\r\n])[^\S\r\n]*").unwrap());
static SPACE_BEFORE_PUNCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+([,.!?])").unwrap());

pub fn remove_filler_words(text: &str, language: Option<&str>) -> String {
    let base = language
        .and_then(|l| l.split(['-', '_']).next())
        .map(|l| l.to_lowercase())
        .unwrap_or_default();
    let fillers: HashSet<String> = UNIVERSAL_FILLERS
        .iter()
        .chain(language_fillers(&base))
        .map(|w| w.to_lowercase())
        .collect();

    // Walk the words; drop fillers (plus a directly following , or .). A filler
    // that starts a sentence hands its capital letter to the next word.
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut capitalize_next = false;
    let mut i = 0;
    while i < chars.len() {
        if is_word_char(chars[i]) && (i == 0 || !is_word_char(chars[i - 1])) {
            let mut j = i;
            while j < chars.len() && is_word_char(chars[j]) {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            if fillers.contains(&word.to_lowercase()) {
                let before = out.trim_end_matches([' ', '\t']);
                let sentence_start = before.is_empty() || before.ends_with(['.', '!', '?', '\n']);
                let mut k = j;
                if k < chars.len() && (chars[k] == ',' || chars[k] == '.') {
                    k += 1;
                }
                if sentence_start {
                    capitalize_next = true;
                }
                i = k;
                continue;
            }
            if capitalize_next {
                let mut w = word.chars();
                if let Some(first) = w.next() {
                    if first.is_lowercase() {
                        out.extend(first.to_uppercase());
                        out.push_str(w.as_str());
                    } else {
                        out.push_str(&word);
                    }
                }
                capitalize_next = false;
            } else {
                out.push_str(&word);
            }
            i = j;
            continue;
        }
        if matches!(chars[i], '.' | '!' | '?') {
            capitalize_next = false;
        }
        out.push(chars[i]);
        i += 1;
    }
    let out = MULTI_SPACE.replace_all(&out, " ");
    let out = SPACE_AROUND_NEWLINE.replace_all(&out, "$1");
    let out = SPACE_BEFORE_PUNCT.replace_all(&out, "$1");
    out.trim().to_string()
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Dedupe, trim and cap the custom word list (same limits as T3 Code).
pub fn normalize_custom_words(words: &[CustomWord]) -> Vec<CustomWord> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in words {
        let term = norm(&entry.term);
        if term.is_empty() || term.chars().count() > 50 || !seen.insert(term.to_lowercase()) {
            continue;
        }
        let mut aliases = Vec::new();
        for alias in &entry.aliases {
            let a = norm(alias);
            if a.is_empty() || a.chars().count() > 50 || !seen.insert(a.to_lowercase()) {
                continue;
            }
            aliases.push(a);
            if aliases.len() == 8 {
                break;
            }
        }
        out.push(CustomWord { term, aliases });
        if out.len() == 100 {
            break;
        }
    }
    out
}

fn match_key(v: &str) -> String {
    v.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

fn is_ascii_key(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn soundex(value: &str) -> String {
    let upper: Vec<char> = value.to_uppercase().chars().collect();
    let code = |c: char| match c {
        'B' | 'F' | 'P' | 'V' => '1',
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => '2',
        'D' | 'T' => '3',
        'L' => '4',
        'M' | 'N' => '5',
        'R' => '6',
        _ => '0',
    };
    let Some(&first) = upper.first() else { return "000".into() };
    let mut previous = code(first);
    let mut result = first.to_string();
    for &c in &upper[1..] {
        let next = code(c);
        if next != '0' && next != previous {
            result.push(next);
        }
        previous = next;
    }
    result.push_str("000");
    result.chars().take(4).collect()
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 0..a.len() {
        let mut cur = vec![i + 1];
        for j in 0..b.len() {
            cur.push((cur[j] + 1).min(prev[j + 1] + 1).min(prev[j] + usize::from(a[i] != b[j])));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn preserve_case(original: &str, replacement: &str) -> String {
    let letters: Vec<char> = original.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() > 1 && letters.iter().all(|c| !c.is_lowercase()) {
        return replacement.to_uppercase();
    }
    if letters.first().is_some_and(|c| c.is_uppercase()) {
        let mut chars = replacement.chars();
        if let Some(f) = chars.next() {
            return f.to_uppercase().chain(chars).collect();
        }
    }
    replacement.to_string()
}

fn is_unspaced(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F)
}

fn is_letter(c: char) -> bool {
    c.is_alphanumeric() && !is_unspaced(c)
}

/// Fuzzy-matches preferred terms (edit distance + soundex) and rewrites aliases.
pub struct TextCorrector {
    keys: Vec<(String, Vec<char>)>,
    /// (spelling lowercase chars, term), longest first.
    spellings: Vec<(Vec<char>, String)>,
}

impl TextCorrector {
    /// `fuzzy_terms`: terms matched by similarity. `dictionary`: exact aliases.
    pub fn new(fuzzy_terms: &[String], dictionary: &[CustomWord]) -> Self {
        let mut keys = Vec::new();
        for word in fuzzy_terms {
            let mut sources = vec![word.clone()];
            if word.contains('&') {
                sources.push(word.replace('&', " and "));
            }
            let mut seen = HashSet::new();
            for s in sources {
                let key = match_key(&s);
                if key.chars().count() >= 2 && is_ascii_key(&key) && seen.insert(key.clone()) {
                    keys.push((word.clone(), key.chars().collect()));
                }
            }
        }
        let mut spellings: Vec<(Vec<char>, String)> = dictionary
            .iter()
            .flat_map(|d| {
                std::iter::once(&d.term)
                    .chain(d.aliases.iter())
                    .map(|s| (s.to_lowercase().chars().collect(), d.term.clone()))
            })
            .collect();
        spellings.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        TextCorrector { keys, spellings }
    }

    fn best_match(&self, phrase: &str) -> Option<(String, f64)> {
        let key = match_key(phrase);
        if !is_ascii_key(&key) || key.len() > 50 {
            return None;
        }
        let kc: Vec<char> = key.chars().collect();
        let mut best: Option<(String, f64)> = None;
        for (word, ck) in &self.keys {
            if kc.len().min(ck.len()) < 4 && kc != *ck {
                continue;
            }
            let longest = kc.len().max(ck.len()) as f64;
            if (kc.len() as f64 - ck.len() as f64).abs() > (longest * 0.25).max(2.0) {
                continue;
            }
            let distance = edit_distance(&kc, ck) as f64 / longest;
            let cks: String = ck.iter().collect();
            let alpha = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
            let score = if alpha(&key) && alpha(&cks) && soundex(&key) == soundex(&cks) {
                distance * 0.3
            } else {
                distance
            };
            if score < 0.18 && best.as_ref().is_none_or(|b| score < b.1) {
                best = Some((word.clone(), score));
            }
        }
        best
    }

    fn apply_fuzzy(&self, text: &str) -> String {
        if self.keys.is_empty() {
            return text.to_string();
        }
        // Tokens: letter (anything non-space)* letter, measured in byte offsets.
        let mut tokens: Vec<(usize, usize)> = Vec::new();
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut i = 0;
        while i < chars.len() {
            if !is_letter(chars[i].1) {
                i += 1;
                continue;
            }
            let start = i;
            let mut last_letter = i;
            let mut j = i + 1;
            while j < chars.len() && !chars[j].1.is_whitespace() && !is_unspaced(chars[j].1) {
                if is_letter(chars[j].1) {
                    last_letter = j;
                }
                j += 1;
            }
            let end_byte = chars[last_letter].0 + chars[last_letter].1.len_utf8();
            tokens.push((chars[start].0, end_byte));
            // Continue after the last letter (trailing punctuation is not part of the token).
            i = last_letter + 1;
        }
        let mut out = String::new();
        let mut cursor = 0;
        let mut index = 0;
        while index < tokens.len() {
            let mut best: Option<(usize, String, f64)> = None;
            for count in (1..=4.min(tokens.len() - index)).rev() {
                let slice = &tokens[index..index + count];
                let joined_by_spaces = slice.windows(2).all(|w| {
                    let gap = &text[w[0].1..w[1].0];
                    !gap.is_empty() && gap.chars().all(|c| c == '\t' || (c.is_whitespace() && c != '\n' && c != '\r'))
                });
                if !joined_by_spaces {
                    continue;
                }
                if let Some((word, score)) = self.best_match(&text[slice[0].0..slice[count - 1].1]) {
                    let better = match &best {
                        None => true,
                        Some((bc, _, bs)) => score < *bs || (score == *bs && count < *bc),
                    };
                    if better {
                        best = Some((count, word, score));
                    }
                }
            }
            let Some((count, word, _)) = best else {
                index += 1;
                continue;
            };
            let (start, _) = tokens[index];
            out.push_str(&text[cursor..start]);
            out.push_str(&preserve_case(&text[start..tokens[index].1], &word));
            cursor = tokens[index + count - 1].1;
            index += count;
        }
        out.push_str(&text[cursor..]);
        out
    }

    pub fn apply(&self, text: &str) -> String {
        if self.spellings.is_empty() {
            return self.apply_fuzzy(text);
        }
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let lower: Vec<char> = chars.iter().map(|(_, c)| c.to_lowercase().next().unwrap_or(*c)).collect();
        let word_char = |c: char| (c.is_alphanumeric() || c == '_') && !is_unspaced(c);
        let mut out = String::new();
        let mut cursor_byte = 0;
        let mut i = 0;
        while i < chars.len() {
            if i > 0 && word_char(chars[i - 1].1) {
                i += 1;
                continue;
            }
            let hit = self.spellings.iter().find(|(sp, _)| {
                let end = i + sp.len();
                end <= chars.len()
                    && lower[i..end] == sp[..]
                    && (end == chars.len() || !word_char(chars[end].1))
            });
            if let Some((sp, term)) = hit {
                let start_byte = chars[i].0;
                let end = i + sp.len();
                let end_byte = chars.get(end).map_or(text.len(), |c| c.0);
                out.push_str(&self.apply_fuzzy(&text[cursor_byte..start_byte]));
                out.push_str(term);
                cursor_byte = end_byte;
                i = end;
            } else {
                i += 1;
            }
        }
        out.push_str(&self.apply_fuzzy(&text[cursor_byte..]));
        out
    }
}

/// transcribe.cpp wants the GGUF's exact language spelling (e.g. "de-DE").
pub fn native_language(advertised: &[String], language: &str) -> Option<String> {
    if language.is_empty() || language == "auto" {
        return None;
    }
    let tag = |v: &str| v.to_lowercase().replace('_', "-");
    let wanted = tag(language);
    advertised
        .iter()
        .find(|e| *e == language)
        .or_else(|| advertised.iter().find(|e| tag(e) == wanted))
        .or_else(|| advertised.iter().find(|e| tag(e).split('-').next() == Some(wanted.as_str())))
        .cloned()
        .or_else(|| Some(language.to_string()))
}

/// Detected language may come back as a code ("en", "en-US") or a name ("English").
pub fn normalize_detected(value: &str) -> Option<String> {
    let v = value.trim().to_lowercase();
    let named = match v.as_str() {
        "english" => Some("en"),
        "german" => Some("de"),
        "french" => Some("fr"),
        "polish" => Some("pl"),
        "spanish" => Some("es"),
        "portuguese" => Some("pt"),
        "italian" => Some("it"),
        "russian" => Some("ru"),
        _ => None,
    };
    if let Some(n) = named {
        return Some(n.into());
    }
    let base = v.split(['-', '_']).next()?;
    (base.len() >= 2 && base.len() <= 3 && base.chars().all(|c| c.is_ascii_lowercase())).then(|| base.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_fillers_and_fixes_capitals() {
        assert_eq!(remove_filler_words("Um, so we should uh go.", Some("en")), "So we should go.");
        assert_eq!(remove_filler_words("I think, um, it works. Uh yes it does", Some("en")), "I think, it works. Yes it does");
        assert_eq!(remove_filler_words("umbrella hmm", Some("en")), "umbrella");
        assert_eq!(remove_filler_words("Äh, das ist gut", Some("de-DE")), "Das ist gut");
    }

    #[test]
    fn corrects_custom_words() {
        let dict = normalize_custom_words(&[
            CustomWord { term: "Kubernetes".into(), aliases: vec![] },
            CustomWord { term: "speakerss".into(), aliases: vec!["speakers s".into()] },
        ]);
        let terms: Vec<String> = dict.iter().map(|d| d.term.clone()).collect();
        let c = TextCorrector::new(&terms, &dict);
        assert_eq!(c.apply("deploy it on kubernetis today"), "deploy it on Kubernetes today");
        assert_eq!(c.apply("Kubernetis rocks"), "Kubernetes rocks");
        assert_eq!(c.apply("open speakers s now"), "open speakerss now");
        assert_eq!(c.apply("nothing here"), "nothing here");
    }

    #[test]
    fn languages() {
        let adv = vec!["en-US".to_string(), "de-DE".to_string()];
        assert_eq!(native_language(&adv, "de").as_deref(), Some("de-DE"));
        assert_eq!(native_language(&adv, "auto"), None);
        assert_eq!(normalize_detected("English").as_deref(), Some("en"));
        assert_eq!(normalize_detected("pt-BR").as_deref(), Some("pt"));
    }
}
