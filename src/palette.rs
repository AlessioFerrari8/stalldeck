//! What the command palette lists, and which of it a query finds.
//!
//! Ranking only: the dialog, its keys and the actions themselves are the client's. An action is a
//! type parameter here, so this module does not know what the deck can do.

use nucleo_matcher::chars::{graphemes, normalize, to_lower_case};
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};
use unicode_width::UnicodeWidthChar;

/// How much of an item's text a query is matched against, in characters.
pub const TEXT_SEARCHED: usize = 1024;
/// How much of a query is read, in characters.
pub const QUERY_READ: usize = 128;

/// What an item stands for in the deck.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target<A> {
    /// An action the deck can take, of the caller's own type.
    Action(A),
    /// A pane, by its id.
    Pane(u64),
    /// A workspace, by its name.
    Workspace(String),
    /// A folder, shown as the path would be typed.
    Folder(String),
}

/// One thing the palette can show and run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item<A> {
    /// What choosing it does or opens.
    pub target: Target<A>,
    /// The text that is searched and shown.
    pub text: String,
    /// The key that does the same, shown at the end of the line, if there is one.
    pub key: Option<String>,
}

/// One item the query found, and where it matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit<'a, A> {
    /// The item that matched.
    pub item: &'a Item<A>,
    /// The places `query` matched in the item's text, in characters (not bytes or cells), sorted
    /// and without repeats. A combining mark that belongs to a matched letter is a place of its
    /// own, since the dialog draws the letter and its marks bold.
    pub places: Vec<usize>,
}

/// A combining or joining mark: a character that belongs to the one before it, or to nothing.
fn is_mark(c: char) -> bool {
    UnicodeWidthChar::width(c) == Some(0)
}

/// Lower case, with an accent taken off its letter, so that a name is found whichever way the
/// accent was typed.
fn fold(c: char) -> char {
    normalize(to_lower_case(c))
}

/// Builds the matcher's view of a text: one folded character per grapheme, and for every
/// grapheme the range of character places it covers.
fn prepare(text: &str) -> (Vec<char>, Vec<(usize, usize)>) {
    let cut: String = text.chars().take(TEXT_SEARCHED).collect();
    let bases: Vec<char> = graphemes(&cut).collect();
    let mut hay = Vec::with_capacity(bases.len());
    let mut spans = Vec::with_capacity(bases.len());
    let mut chars = cut.chars().enumerate().peekable();
    while let Some((place, c)) = chars.next() {
        if hay.len() < bases.len() && c == bases[hay.len()] {
            let start = place;
            hay.push(fold(c));
            let mut end = place + 1;
            // The rest of the grapheme: combining and joining marks belong to its base.
            while let Some(&(next_place, next_c)) = chars.peek() {
                if hay.len() < bases.len() && next_c == bases[hay.len()] {
                    break;
                }
                chars.next();
                end = next_place + 1;
            }
            spans.push((start, end));
        } else if let Some(last) = spans.last_mut() {
            // A leading mark belongs to nothing; one after a base was not taken above only by
            // accident of the iterator, so keep it with the grapheme before it.
            last.1 = place + 1;
        }
    }
    (hay, spans)
}

/// Builds the pattern of a query, one fuzzy atom per word, with case and accents folded away.
/// Returns `None` for a query that has nothing to search for.
fn pattern(query: &str) -> Option<Pattern> {
    let folded: String = query
        .chars()
        .filter(|c| !is_mark(*c))
        .take(QUERY_READ)
        .map(fold)
        .collect();
    let mut pattern = Pattern::new("", CaseMatching::Respect, Normalization::Never, AtomKind::Fuzzy);
    for word in folded.split_whitespace() {
        pattern.atoms.push(Atom::new(
            word,
            CaseMatching::Respect,
            Normalization::Never,
            AtomKind::Fuzzy,
            false,
        ));
    }
    (!pattern.atoms.is_empty()).then_some(pattern)
}

/// Keeps one matcher, which allocates a large slab, and ranks items with it again and again.
#[derive(Default)]
pub struct Ranker {
    matcher: Matcher,
}

impl Ranker {
    /// The best `limit` items the query finds: by score, and equal scores in the order the items
    /// came. A query with no word (empty or only marks) gives the first `limit` items in the
    /// order they came, with no places. Items are all read, so the limit cuts only the result.
    pub fn best<'a, A>(&mut self, items: &'a [Item<A>], query: &str, limit: usize) -> Vec<Hit<'a, A>> {
        if limit == 0 {
            return Vec::new();
        }
        let Some(pattern) = pattern(query) else {
            return items
                .iter()
                .take(limit)
                .map(|item| Hit {
                    item,
                    places: Vec::new(),
                })
                .collect();
        };
        let mut indices = Vec::new();
        let mut ranked: Vec<(u32, usize, Vec<usize>)> = Vec::new();
        for (order, item) in items.iter().enumerate() {
            let (hay, spans) = prepare(&item.text);
            indices.clear();
            let Some(score) = pattern.indices(Utf32Str::Unicode(&hay), &mut self.matcher, &mut indices) else {
                continue;
            };
            let mut places = Vec::new();
            for &index in &indices {
                if let Some(&(start, end)) = spans.get(index as usize) {
                    places.extend(start..end);
                }
            }
            places.sort_unstable();
            places.dedup();
            ranked.push((score, order, places));
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        ranked.truncate(limit);
        ranked
            .into_iter()
            .map(|(_, order, places)| Hit {
                item: &items[order],
                places,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::thread_cpu_time;
    use std::time::Duration;

    /// Stands for the actions of the deck, which this module does not name.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Act {
        New,
        Restart,
        Rename,
        Resume,
        Quit,
    }

    fn action(act: Act, text: &str, key: &str) -> Item<Act> {
        Item {
            target: Target::Action(act),
            text: text.into(),
            key: Some(key.into()),
        }
    }

    fn menu() -> Vec<Item<Act>> {
        vec![
            action(Act::New, "New pane", "n"),
            action(Act::Restart, "Restart pane", "r"),
            action(Act::Rename, "Rename pane", "R"),
            action(Act::Resume, "Resume session", "e"),
            action(Act::Quit, "Quit", "q"),
        ]
    }

    /// Items that stand for nothing but their text.
    fn texts(texts: &[&str]) -> Vec<Item<Act>> {
        texts
            .iter()
            .map(|text| Item {
                target: Target::Workspace(text.to_string()),
                text: text.to_string(),
                key: None,
            })
            .collect()
    }

    fn found<'a>(items: &'a [Item<Act>], query: &str) -> Vec<&'a str> {
        Ranker::default()
            .best(items, query, usize::MAX)
            .iter()
            .map(|hit| hit.item.text.as_str())
            .collect()
    }

    /// The places `query` matches in `text`, which it must find.
    fn places(text: &str, query: &str) -> Vec<usize> {
        let items = texts(&[text]);
        let hits = Ranker::default().best(&items, query, 1);
        assert_eq!(hits.len(), 1, "{query:?} finds {text:?}");
        hits[0].places.clone()
    }

    #[test]
    fn empty_query_lists_actions_in_menu_order() {
        let mut items = menu();
        items.push(Item {
            target: Target::Pane(1),
            text: "api".into(),
            key: None,
        });
        for query in ["", "   ", "\u{301}"] {
            let hits = Ranker::default().best(&items, query, 12);
            assert!(hits.iter().map(|hit| hit.item).eq(&items), "{query:?}");
            assert!(hits.iter().all(|hit| hit.places.is_empty()), "{query:?}");
        }
        assert_eq!(Ranker::default().best(&items, "", 2).len(), 2);
    }

    #[test]
    fn fuzzy_finds_restart_from_rst() {
        let items = menu();
        let hits = Ranker::default().best(&items, "rst", 12);
        assert_eq!(hits[0].item.target, Target::Action(Act::Restart));
        assert_eq!(hits[0].item.key.as_deref(), Some("r"));
        assert!(!found(&items, "rst").contains(&"Quit"));
    }

    #[test]
    fn matched_indices_are_returned() {
        assert_eq!(places("Restart pane", "rst"), [0, 2, 3]);
        assert_eq!(places("Restart pane", "pane"), [8, 9, 10, 11]);
        // Two words that share letters name each place once, in order.
        assert_eq!(places("Restart pane", "pane an"), [8, 9, 10, 11]);
        assert_eq!(places("Restart pane", "pane res"), [0, 1, 2, 8, 9, 10, 11]);
    }

    #[test]
    fn a_place_counts_characters_not_bytes_or_cells() {
        assert_eq!(places("日本 api", "api"), [3, 4, 5]);
        assert_eq!(places("日本 api", "本"), [1]);
        assert_eq!(places("caffè api", "api"), [6, 7, 8]);
    }

    #[test]
    fn an_accent_written_as_two_characters_takes_two_places() {
        let text = "caffe\u{300} api";
        assert_eq!(places(text, "api"), [7, 8, 9]);
        assert_eq!(places(text, "fe"), [3, 4, 5], "the accent belongs to its letter");
        assert_eq!(places("caffe\u{300}", "fe"), [3, 4, 5], "also at the end of the text");
        assert_eq!(
            places("\u{300}api", "a"),
            [1],
            "an accent on nothing belongs to nothing"
        );
    }

    #[test]
    fn a_name_is_found_however_its_accent_is_written() {
        let items = texts(&["caffè", "caffe\u{300}", "caffe"]);
        for query in ["caffè", "caffe\u{300}", "caffe", "CAFFÈ", "CAFFE\u{300}"] {
            assert_eq!(found(&items, query).len(), 3, "{query:?}");
        }
    }

    #[test]
    fn every_character_finds_itself() {
        let mut ranker = Ranker::default();
        for c in ('!'..'\u{3000}').filter(|c| !c.is_whitespace() && !is_mark(*c)) {
            let items = texts(&[&c.to_string()]);
            assert_eq!(
                ranker.best(&items, &c.to_string(), 1).len(),
                1,
                "{c:?} {:x}",
                u32::from(c)
            );
        }
    }

    #[test]
    fn panes_and_workspaces_are_items() {
        let mut items = menu();
        items.push(Item {
            target: Target::Pane(7),
            text: "stalldeck claude".into(),
            key: None,
        });
        items.push(Item {
            target: Target::Workspace("thesis".into()),
            text: "thesis".into(),
            key: None,
        });
        items.push(Item {
            target: Target::Folder("/home/ada/site".into()),
            text: "~/site".into(),
            key: None,
        });
        let mut ranker = Ranker::default();
        for (query, target) in [
            ("claude", Target::Pane(7)),
            ("thesis", Target::Workspace("thesis".into())),
            ("~/si", Target::Folder("/home/ada/site".into())),
        ] {
            assert_eq!(ranker.best(&items, query, 1)[0].item.target, target, "{query:?}");
        }
    }

    #[test]
    fn ties_keep_menu_order() {
        let items = menu();
        assert_eq!(found(&items, "re"), ["Restart pane", "Rename pane", "Resume session"]);
        let reversed: Vec<_> = items.into_iter().rev().collect();
        assert_eq!(
            found(&reversed, "re"),
            ["Resume session", "Rename pane", "Restart pane"]
        );
    }

    #[test]
    fn the_best_come_first_and_no_more_than_asked() {
        let items = texts(&["a-p-i", "a pi", "api", "web"]);
        assert_eq!(found(&items, "api")[0], "api");
        let hits = Ranker::default().best(&items, "api", 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].item.text, "api",
            "the limit cuts what is ranked, not what is read"
        );
        assert!(Ranker::default().best(&items, "api", 0).is_empty());
    }

    #[test]
    fn letter_case_never_matters() {
        let items = texts(&["Restart pane", "RESTART PANE", "restart pane"]);
        for query in ["restart", "RESTART", "ReStArT"] {
            assert_eq!(
                found(&items, query),
                ["Restart pane", "RESTART PANE", "restart pane"],
                "{query:?}"
            );
        }
        assert_eq!(found(&texts(&["ДОМ"]), "дом"), ["ДОМ"]);
        assert_eq!(found(&texts(&["дом"]), "ДОМ"), ["дом"]);
    }

    #[test]
    fn all_words_must_match_in_any_order() {
        let items = texts(&["Restart pane", "Restart daemon", "New pane"]);
        assert_eq!(found(&items, "pane restart"), ["Restart pane"]);
        assert_eq!(found(&items, "  restart   pane "), ["Restart pane"]);
        assert!(found(&items, "restart nothing").is_empty());
    }

    #[test]
    fn signs_are_ordinary_characters() {
        for sign in ["!", "^", "$", "'", "\\"] {
            let with = [format!("{sign}api"), format!("api{sign}")];
            let items = texts(&["api", &with[0], &with[1]]);
            assert_eq!(found(&items, &with[0]), [with[0].as_str()], "{sign} in front");
            assert_eq!(found(&items, &with[1]), [with[1].as_str()], "{sign} behind");
        }
        // A backslash does not join two words either.
        assert_eq!(found(&texts(&["pane C:\\"]), "C:\\ pane"), ["pane C:\\"]);
        assert!(found(&texts(&["日本"]), "日\\").is_empty());
    }

    #[test]
    fn only_the_start_of_a_long_text_is_searched() {
        let inside = format!("{}z", "a".repeat(TEXT_SEARCHED - 1));
        assert_eq!(places(&inside, "z"), [TEXT_SEARCHED - 1]);
        let outside = format!("{}z", "a".repeat(TEXT_SEARCHED));
        assert!(found(&texts(&[&outside]), "z").is_empty());
    }

    #[test]
    fn only_the_start_of_a_long_query_is_read() {
        let query = "a".repeat(QUERY_READ);
        let items = texts(&[&query]);
        assert_eq!(found(&items, &format!("{query}z")).len(), 1);
        assert!(found(&items, &format!("{}z", &query[1..])).is_empty());
    }

    /// The bound is on the time of the processor, which a busy machine does not stretch: an unoptimised build
    /// needs some 70 ms of it, and seconds when more of a long text or query is read than the two limits say.
    #[test]
    fn long_texts_and_queries_neither_panic_nor_take_long() {
        const LONG: usize = 64 * 1024;
        let long = [
            "a",
            "ab ",
            "è",
            "e\u{300}",
            "\u{300}",
            "日",
            "👩\u{200d}",
            " ",
            "\\",
            "\0",
        ]
        .map(|part| part.repeat(LONG / part.len()));
        let items = texts(&long.each_ref().map(String::as_str));
        let mut ranker = Ranker::default();
        let before = thread_cpu_time();
        for query in long.iter().map(String::as_str).chain(["a", "ab", "日"]) {
            ranker.best(&items, query, 12);
        }
        let used = thread_cpu_time() - before;
        assert!(used < Duration::from_millis(500), "{used:?}");
    }
}
