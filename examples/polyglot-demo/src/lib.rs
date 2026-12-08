use std::collections::HashMap;

/// Counts how often each word appears.
pub fn word_count(text: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for word in text.split_whitespace() {
        *counts.entry(word.to_lowercase()).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_words() {
        assert_eq!(word_count("a b a")["a"], 2);
    }
}
