use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use super::{is_message, message_text};

/// Align a journal role with its editable transcript. Intern whole messages by equality,
/// not hash or prefix: a quote, attachment or the project context is not a match.
pub struct MessagePairs<'a> {
    first_context: Option<Cow<'a, str>>,
    keys: HashMap<Cow<'a, str>, usize>,
    places: Vec<(usize, usize)>,
    sent: Vec<Option<usize>>,
}

impl<'a> MessagePairs<'a> {
    /// User and steer events both occupy transcript user slots.
    pub fn users(items: &'a [Value]) -> Self {
        Self::new(items, "user")
    }

    pub(crate) fn replies(items: &'a [Value]) -> Self {
        Self::new(items, "assistant")
    }

    fn new(items: &'a [Value], role: &str) -> Self {
        let mut first_context = None;
        let mut keys = HashMap::new();
        let mut places = Vec::new();
        for (i, item) in items.iter().enumerate().filter(|(_, item)| is_message(item, role)) {
            let mut text = message_text(item);
            if role == "assistant" && text.trim().is_empty() {
                continue;
            }
            if role == "user"
                && places.is_empty()
                && text.starts_with("<context>")
                && let Some((_, tail)) = text.split_once("</context>")
            {
                let tail = tail
                    .strip_prefix("\n\n")
                    .or_else(|| tail.strip_prefix("\n"))
                    .unwrap_or(tail);
                let body = match &text {
                    Cow::Borrowed(s) => Cow::Borrowed(&s[text.len() - tail.len()..]),
                    Cow::Owned(_) => Cow::Owned(tail.to_owned()),
                };
                first_context = Some(text);
                text = body;
            }
            let next = keys.len();
            places.push((i, *keys.entry(text).or_insert(next)));
        }
        let sent = Vec::with_capacity(places.len());
        Self {
            first_context,
            keys,
            places,
            sent,
        }
    }

    /// Record the next journal message and return its zero-based journal ordinal.
    pub fn push(&mut self, text: &str) -> usize {
        let ordinal = self.sent.len();
        // A literal <context> in the first draft suppresses automatic injection.
        // In that case the journal contains the entire block, not just the tail.
        if ordinal == 0
            && let Some(first) = self.first_context.take()
            && first == text
        {
            let next = self.keys.len();
            let key = *self.keys.entry(first).or_insert(next);
            self.places[0].1 = key;
        }
        self.sent.push(self.keys.get(text).copied());
        ordinal
    }

    /// A repeated message that lost one occurrence is not a unique live cut.
    pub fn missing_copy(&self, target: usize) -> bool {
        let Some(Some(key)) = self.sent.get(target) else {
            return true;
        };
        self.places.iter().filter(|(_, k)| k == key).count()
            < self.sent.iter().filter(|k| k.as_ref() == Some(key)).count()
    }

    /// Find one selected journal event. At equal keys the newest pair wins. Most
    /// histories (including prefix deletions) resolve in the linear suffix pass.
    pub fn locate(mut self, target: usize) -> Option<usize> {
        self.sent.get(target).copied().flatten()?;
        while let Some(&(index, key)) = self.places.last() {
            let last = self.sent.pop()?;
            if last.is_none() {
                continue;
            }
            if last != Some(key) {
                self.sent.push(last);
                break;
            }
            if self.sent.len() == target {
                return Some(index);
            }
            self.places.pop();
        }
        // Carry only the selected match along the longest common subsequence. One
        // row instead of a backtracking matrix; refuse pathological edits rather
        // than spending unbounded time or guessing a destructive cut.
        let mut row = vec![(0usize, None); self.places.len() + 1];
        let mut budget = 32_000_000usize;
        for (ordinal, sent) in self.sent.into_iter().enumerate() {
            let Some(sent) = sent else {
                continue;
            };
            budget = budget.checked_sub(self.places.len())?;
            let mut diagonal = row[0];
            for (i, &(index, key)) in self.places.iter().enumerate() {
                let above = row[i + 1];
                row[i + 1] = if key == sent {
                    (diagonal.0 + 1, if ordinal == target { Some(index) } else { diagonal.1 })
                } else if above.0 >= row[i].0 {
                    above
                } else {
                    row[i]
                };
                diagonal = above;
            }
        }
        row.last()?.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::user_message;

    fn locate(sent: &[&str], kept: &[&str], target: usize) -> Option<usize> {
        let items: Vec<_> = kept.iter().map(|s| user_message(s, &[])).collect();
        let mut pairs = MessagePairs::users(&items);
        for text in sent {
            pairs.push(text);
        }
        pairs.locate(target)
    }

    #[test]
    fn exact_messages_only_and_latest_copy_wins() {
        let kept = ["<context>AGENTS.md: go</context>\n\nquote go", "go"];
        let sent = ["quote go", "go", "go"];
        assert_eq!(locate(&sent, &kept, 0), Some(0));
        assert_eq!(locate(&sent, &kept, 1), None);
        assert_eq!(locate(&sent, &kept, 2), Some(1));
        assert_eq!(locate(&["go"], &kept[..1], 0), None);
        assert_eq!(locate(&kept, &kept, 0), Some(0));
    }

    #[test]
    fn anchors_override_a_later_duplicate_across_insertions_and_deletions() {
        let sent = ["repeat", "anchor", "repeat", "removed"];
        let kept = ["repeat", "inserted", "anchor", "changed"];
        assert_eq!(locate(&sent, &kept, 0), Some(0));
        assert_eq!(locate(&sent, &kept, 1), Some(2));
        assert_eq!(locate(&sent, &kept, 2), None);
        assert_eq!(locate(&sent, &kept, 3), None);
    }
}
