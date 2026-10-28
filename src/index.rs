use std::collections::{
   BTreeMap,
   BTreeSet,
   HashMap,
};

pub struct InvertedIndex<A> {
   elems:    BTreeMap<String, A>,
   unigrams: HashMap<char, BTreeSet<String>>,
   bigrams:  HashMap<(char, char), BTreeSet<String>>,
   trigrams: HashMap<(char, char, char), BTreeSet<String>>,
}

impl<A: Clone> InvertedIndex<A> {
   pub fn new() -> Self {
      Self {
         elems:    BTreeMap::new(),
         unigrams: HashMap::new(),
         bigrams:  HashMap::new(),
         trigrams: HashMap::new(),
      }
   }

   pub fn insert(&mut self, key: String, value: A) {
      let lower = key
         .chars()
         .flat_map(char::to_lowercase)
         .collect::<Vec<char>>();

      for c in &lower {
         self.unigrams.entry(*c).or_default().insert(key.clone());
      }
      for w in lower.windows(2) {
         self
            .bigrams
            .entry((w[0], w[1]))
            .or_default()
            .insert(key.clone());
      }
      for w in lower.windows(3) {
         self
            .trigrams
            .entry((w[0], w[1], w[2]))
            .or_default()
            .insert(key.clone());
      }
      self.elems.insert(key, value);
   }

   pub fn search(&self, needle: &str) -> BTreeMap<String, A> {
      let lower = needle
         .chars()
         .flat_map(char::to_lowercase)
         .collect::<Vec<char>>();
      let lower_str = lower.iter().collect::<String>();

      let candidate_set = match lower.len() {
         0 => return self.elems.clone(),
         1 => self.unigrams.get(&lower[0]).cloned(),
         2 => self.bigrams.get(&(lower[0], lower[1])).cloned(),
         _ => {
            let mut sets = Vec::<&BTreeSet<String>>::new();
            for w in lower.windows(3) {
               match self.trigrams.get(&(w[0], w[1], w[2])) {
                  Some(s) => sets.push(s),
                  None => return BTreeMap::new(),
               }
            }
            if sets.is_empty() {
               None
            } else {
               let mut iter = sets.into_iter();
               let first = iter.next().unwrap().clone();
               Some(iter.fold(first, |acc, s| acc.intersection(s).cloned().collect()))
            }
         },
      };

      let Some(candidates) = candidate_set else {
         return BTreeMap::new();
      };

      let mut out = BTreeMap::new();
      for key in candidates {
         if key.to_lowercase().contains(&lower_str)
            && let Some(v) = self.elems.get(&key)
         {
            out.insert(key, v.clone());
         }
      }
      out
   }
}

impl<A: Clone> Default for InvertedIndex<A> {
   fn default() -> Self {
      Self::new()
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn naive_search(haystack: &BTreeMap<String, usize>, needle: &str) -> BTreeMap<String, usize> {
      let needle_l = needle.to_lowercase();
      haystack
         .iter()
         .filter(|(k, _)| k.to_lowercase().contains(&needle_l))
         .map(|(k, v)| (k.clone(), *v))
         .collect()
   }

   fn check(haystack: BTreeMap<String, usize>, needle: &str) {
      let mut idx = InvertedIndex::new();
      for (k, v) in &haystack {
         idx.insert(k.clone(), *v);
      }
      let expected = naive_search(&haystack, needle);
      let actual = idx.search(needle);
      assert_eq!(actual, expected, "needle={needle:?} haystack={haystack:?}");
   }

   fn map(keys: &[&str]) -> BTreeMap<String, usize> {
      keys
         .iter()
         .enumerate()
         .map(|(v, k)| (k.to_string(), v))
         .collect()
   }

   #[test]
   fn empty_haystack() {
      check(BTreeMap::new(), "abc");
   }

   #[test]
   fn empty_needle_returns_all() {
      check(map(&["foo", "bar"]), "");
   }

   #[test]
   fn single_char_needle() {
      check(map(&["foo", "bar", "baz"]), "f");
      check(map(&["foo", "bar", "baz"]), "a");
      check(map(&["foo", "bar", "baz"]), "z");
   }

   #[test]
   fn case_insensitive() {
      check(map(&["Foo", "BAR"]), "F");
      check(map(&["Foo", "BAR"]), "f");
      check(map(&["Foo", "BAR"]), "bar");
      check(map(&["Foo", "BAR"]), "BaR");
   }

   #[test]
   fn substring_match() {
      check(map(&["alphabet", "beta", "gamma"]), "ab");
      check(map(&["alphabet", "beta", "gamma"]), "et");
   }

   #[test]
   fn long_needle() {
      check(map(&["hello world", "hellow", "hell"]), "hellow");
   }

   #[test]
   fn no_match() {
      check(map(&["foo", "bar"]), "xyz");
   }
}
