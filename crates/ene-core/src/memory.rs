//! How stored memories are matched, searched and ranked.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    hash::Hash,
};

/// Whether two memory texts describe the same recollection. `記憶の整理` may
/// paraphrase a forgotten fact, so an exact match would let it back in.
pub fn resembles_memory(left: &str, right: &str) -> bool {
    let left = normalized_memory(left);
    let right = normalized_memory(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let shortest = left.chars().count().min(right.chars().count());
    if shortest >= 4 && (left.contains(&right) || right.contains(&left)) {
        return true;
    }
    memory_overlap(&left, &right) >= MEMORY_DICE_THRESHOLD
}

/// Drops spacing and punctuation so `苺ミルク が 好き` and `苺ミルクが好き` are
/// compared on their content rather than their formatting.
fn normalized_memory(text: &str) -> String {
    text.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Sørensen–Dice similarity over character bigrams. Texts with fewer than
/// three distinct bigrams are too short for overlap to mean anything.
fn memory_overlap(left: &str, right: &str) -> f64 {
    fn bigrams(text: &str) -> HashSet<(char, char)> {
        text.chars().zip(text.chars().skip(1)).collect()
    }
    let left = bigrams(left);
    let right = bigrams(right);
    if left.len().min(right.len()) < 3 {
        return 0.0;
    }
    2.0 * left.intersection(&right).count() as f64 / (left.len() + right.len()) as f64
}

const MEMORY_DICE_THRESHOLD: f64 = 0.65;

/// How many terms one query may hand to the full-text index.
const TERM_LIMIT: usize = 16;

fn wide(character: char) -> bool {
    let code = u32::from(character);
    (0x3000..=0x30FF).contains(&code)
        || (0x3400..=0x4DBF).contains(&code)
        || (0x4E00..=0x9FFF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0xFF00..=0xFFEF).contains(&code)
}

/// Terms for a `trigram` FTS5 index. ASCII words stay whole, while CJK runs
/// become overlapping three-character windows: a spaced query such as
/// `苺ミルクは好き` then still matches a stored `苺ミルクが好き` through `ミルク`,
/// where a single phrase would fail on the differing particle.
pub fn fts_terms(query: &str) -> Vec<String> {
    query
        .split(|character: char| !character.is_alphanumeric())
        .flat_map(|word| {
            let characters: Vec<char> = word.chars().collect();
            let window = if characters.iter().copied().any(wide) {
                3
            } else {
                // A shorter word has no trigram the index could hold.
                characters.len().max(3)
            };
            characters
                .windows(window)
                .map(|term| format!("\"{}\"", term.iter().collect::<String>()))
                .collect::<Vec<_>>()
        })
        .take(TERM_LIMIT)
        .collect()
}

/// Cosine similarity between a query vector and a stored little-endian `f32`
/// vector.
///
/// The stored vector is decoded four bytes at a time without an intermediate
/// `Vec`, so ranking a recall allocates nothing per candidate. A width
/// mismatch, a non-finite component or a zero-length vector yields `None`
/// instead of a meaningless score.
pub fn cosine_le_f32(query: &[f32], vector: &[u8]) -> Option<f32> {
    let (components, remainder) = vector.as_chunks::<4>();
    if !remainder.is_empty() || components.len() != query.len() {
        return None;
    }
    let (dot, left, right) = query.iter().zip(components).fold(
        (0.0f32, 0.0f32, 0.0f32),
        |(dot, left, right), (query, component)| {
            let stored = f32::from_le_bytes(*component);
            (
                dot + query * stored,
                left + query * query,
                right + stored * stored,
            )
        },
    );
    let score = dot / (left * right).sqrt();
    score.is_finite().then_some(score)
}

/// Joins two rankings of the same things into one relevance for each: a thing
/// both rank high outweighs what only one of them ranks first.
pub fn fuse<T, K: Eq + Hash>(rankings: [Vec<T>; 2], key: impl Fn(&T) -> K) -> Vec<(T, f64)> {
    let mut fused: Vec<(T, f64)> = Vec::new();
    let mut places: HashMap<K, usize> = HashMap::new();
    for ranking in rankings {
        for (rank, item) in ranking.into_iter().enumerate() {
            // The constant of reciprocal rank fusion, which keeps the first few
            // ranks from deciding everything.
            let relevance = 1.0 / (60.0 + rank as f64);
            match places.entry(key(&item)) {
                Entry::Occupied(place) => fused[*place.get()].1 += relevance,
                Entry::Vacant(place) => {
                    place.insert(fused.len());
                    fused.push((item, relevance));
                }
            }
        }
    }
    fused
}

/// How strongly a memory answers: its relevance, weighed by its importance and
/// by how recently it was used. An important memory fades more slowly.
pub fn recall_score(relevance: f64, importance: u8, last_used: i64, now: i64) -> f64 {
    let hours = now.saturating_sub(last_used).max(0) as f64 / 3600.0;
    let weight = f64::from(importance.min(10));
    let half_life_hours = 24.0 * (1.0 + weight).powi(2);
    let recency = 0.2 + 0.8 * (-hours / half_life_hours).exp2();
    relevance * (1.0 + weight) * recency
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_both_rankings_hold_outweighs_what_only_one_ranks_first() {
        let fused = fuse([vec!["words", "both"], vec!["meaning", "both"]], |&item| {
            item
        });
        let relevance = |item| fused.iter().find(|(found, _)| *found == item).unwrap().1;
        assert_eq!(fused.len(), 3);
        assert!(relevance("both") > relevance("words"));
        assert!((relevance("words") - relevance("meaning")).abs() < f64::EPSILON);
    }

    #[test]
    fn explicit_recall_can_rank_forgotten_and_old_relevant_memories() {
        let half_a_year = 180 * 24 * 3600;
        assert!(recall_score(1.0, 0, 0, half_a_year) > 0.0);
        assert!(
            recall_score(1.0, 5, 0, half_a_year) > recall_score(0.01, 5, half_a_year, half_a_year)
        );
        assert!(
            recall_score(1.0, 5, 0, half_a_year) < recall_score(1.0, 5, half_a_year, half_a_year)
        );
    }

    #[test]
    fn a_latin_word_stays_whole_while_a_cjk_run_becomes_three_character_windows() {
        assert_eq!(fts_terms("hedgehog"), ["\"hedgehog\""]);
        assert_eq!(
            fts_terms("苺ミルクは好き"),
            [
                "\"苺ミル\"",
                "\"ミルク\"",
                "\"ルクは\"",
                "\"クは好\"",
                "\"は好き\""
            ]
        );
        // Short tokens cannot index a trigram and are dropped.
        assert_eq!(fts_terms("a, no"), Vec::<String>::new());
        // Punctuation and spacing split the query without losing either half.
        assert_eq!(fts_terms("tea, 紅茶葉。"), ["\"tea\"", "\"紅茶葉\""]);
    }

    #[test]
    fn a_query_never_exceeds_the_term_limit() {
        let query = "苺".repeat(40);
        assert_eq!(fts_terms(&query).len(), TERM_LIMIT);
    }

    #[test]
    fn cosine_compares_a_stored_vector_and_refuses_an_unusable_one() {
        let stored: Vec<u8> = [1.0f32, 0.0, 0.0]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        assert_eq!(cosine_le_f32(&[2.0, 0.0, 0.0], &stored), Some(1.0));
        assert_eq!(cosine_le_f32(&[0.0, 1.0, 0.0], &stored), Some(0.0));
        assert_eq!(cosine_le_f32(&[-3.0, 0.0, 0.0], &stored), Some(-1.0));
        // A different width, a partial component and a zero vector are unusable.
        assert_eq!(cosine_le_f32(&[1.0, 0.0], &stored), None);
        assert_eq!(cosine_le_f32(&[1.0, 0.0, 0.0], &stored[..11]), None);
        assert_eq!(cosine_le_f32(&[0.0, 0.0, 0.0], &stored), None);
        let mut broken = stored.clone();
        broken[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(cosine_le_f32(&[1.0, 0.0, 0.0], &broken), None);
    }

    #[test]
    fn short_memories_need_an_exact_or_containing_match_to_resemble() {
        assert!(!resembles_memory("abc", "xabc"));
        assert!(!resembles_memory("abc", "abd"));
        assert!(resembles_memory("likes tea", "likes tea a lot"));
    }

    #[test]
    fn paraphrased_memories_are_recognized_but_unrelated_ones_are_not() {
        assert!(resembles_memory("苺ミルクが好き", "苺ミルク が 好き"));
        assert!(resembles_memory(
            "The user keeps a tame hedgehog",
            "the user keeps a tame hedgehog."
        ));
        assert!(resembles_memory(
            "利用者は毎朝に紅茶を飲みます",
            "利用者は毎朝、紅茶を飲む"
        ));
        assert!(!resembles_memory(
            "利用者は紅茶が好き",
            "仕事は毎週火曜に始まる"
        ));
        assert!(!resembles_memory(
            "利用者は紅茶が好き",
            "利用者はコーヒーが好き"
        ));
        assert!(!resembles_memory("", "利用者は紅茶が好き"));
    }
}
