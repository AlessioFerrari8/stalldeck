//! What a pane runs when it is not one of the built-in kinds: a program and its arguments, as a list. stalldeck
//! never makes a shell string of it. What is typed as one line is split into words here, and a list that is
//! quoted is quoted only to be read.

use anyhow::{Result, bail, ensure};
use unicode_width::UnicodeWidthChar;

/// The most words of a command, and the most bytes in all of them: far more than a person types, and little
/// enough that a layout with many of them can still be read back.
pub const WORDS_MAX: usize = 100;
pub const BYTES_MAX: usize = 16 << 10;

/// The command of a pane.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandLine {
    /// The program, and then its arguments.
    pub argv: Vec<String>,
    /// The name of the custom agent it is, as the configuration file of who started it had it.
    pub agent: Option<String>,
}

impl CommandLine {
    /// That this can be started at all.
    pub fn check(&self) -> Result<()> {
        ensure!(
            self.argv.first().is_some_and(|program| !program.is_empty()),
            "there is no program to run"
        );
        let bytes = self.argv.iter().map(String::len).sum::<usize>();
        ensure!(
            self.argv.len() <= WORDS_MAX && bytes <= BYTES_MAX,
            "that command is too long: at most {WORDS_MAX} words, and {BYTES_MAX} bytes in all"
        );
        ensure!(
            !self.argv.iter().any(|word| word.contains('\0')),
            "a command cannot hold a zero byte"
        );
        Ok(())
    }

    /// What a pane that runs it is called where a kind is named: the custom agent, else the program without
    /// its folders.
    pub fn label(&self) -> String {
        if let Some(agent) = &self.agent {
            return printable(agent);
        }
        let program = self.argv.first().map_or("", String::as_str);
        let name = program.rsplit('/').find(|part| !part.is_empty()).unwrap_or(program);
        printable(name)
    }

    /// The whole of it on one line, for people to read.
    pub fn shown(&self) -> String {
        shown(&self.argv)
    }
}

/// The words of `text`, as a shell would tell them apart: at blanks, but for what is in quotes or after a `\`.
/// Nothing else of a shell is there: no variables, no globs, no pipes. For those the command is `sh -c '…'`.
pub fn split(text: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => words.extend(word.take()),
            '\'' => loop {
                match chars.next() {
                    Some('\'') => {
                        word.get_or_insert_default();
                        break;
                    }
                    Some(c) => word.get_or_insert_default().push(c),
                    None => bail!("a ' is not closed"),
                }
            },
            '"' => loop {
                let word = word.get_or_insert_default();
                match chars.next() {
                    Some('"') => break,
                    Some('\\') => match chars.next() {
                        Some(c @ ('"' | '\\')) => word.push(c),
                        Some('\n') => {}
                        // As in a shell, it stands for itself before anything else.
                        Some(c) => word.extend(['\\', c]),
                        None => bail!("a \" is not closed"),
                    },
                    Some(c) => word.push(c),
                    None => bail!("a \" is not closed"),
                }
            },
            '\\' => match chars.next() {
                // It joins the line to the next one and is no part of a word.
                Some('\n') => {}
                Some(c) => word.get_or_insert_default().push(c),
                None => bail!("there is nothing after the last \\"),
            },
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    ensure!(!words.is_empty(), "there is no program to run");
    Ok(words)
}

/// `text` without what joins its lines, a `\` right before the end of one, as a shell reads it. The lines of a
/// paste may end in `\r`.
pub fn joined(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\r') => {
                chars.next_if_eq(&'\n');
            }
            Some('\n') => {}
            // With the one before it, so that of two the second joins nothing.
            next => {
                out.push(c);
                out.extend(next);
            }
        }
    }
    out
}

/// `argv` on one line, each word quoted where its end would not be seen otherwise. Nothing runs this line: it is
/// what somebody reads before saying yes, so every character that would not show is spelled out.
pub fn shown(argv: &[String]) -> String {
    // Narrow on purpose: letters of other scripts and the fillers that pass for letters are quoted.
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    let words = argv.iter().map(|word| {
        if !word.is_empty() && word.chars().all(plain) {
            return word.clone();
        }
        format!("'{}'", printable(&word.replace('\'', r"'\''")))
    });
    words.collect::<Vec<_>>().join(" ")
}

/// `text` with what has no shape of its own spelled out: control characters, those that have the text around them
/// drawn in another order or not at all, those that take no room, and every blank but the space.
pub fn printable(text: &str) -> String {
    let hidden = |c: char| {
        // The ranges are what Unicode lets be ignored, and the blank of braille: some of them count as taking
        // room, and as letters.
        c.is_control()
            || (c.is_whitespace() && c != ' ')
            || c.width() == Some(0)
            || matches!(
                c,
                '\u{ad}'
                    | '\u{34f}'
                    | '\u{61c}'
                    | '\u{115f}'..='\u{1160}'
                    | '\u{17b4}'..='\u{17b5}'
                    | '\u{180b}'..='\u{180f}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{2800}'
                    | '\u{3164}'
                    | '\u{fe00}'..='\u{fe0f}'
                    | '\u{feff}'
                    | '\u{ffa0}'
                    | '\u{fff0}'..='\u{fffb}'
                    | '\u{1bca0}'..='\u{1bca3}'
                    | '\u{1d173}'..='\u{1d17a}'
                    | '\u{e0000}'..='\u{e0fff}'
            )
    };
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if hidden(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split(text).unwrap()
    }

    #[test]
    fn a_line_is_split_into_words_and_nothing_is_expanded() {
        assert_eq!(words("npm run dev"), ["npm", "run", "dev"]);
        assert_eq!(words("  cargo\ttest  "), ["cargo", "test"]);
        assert_eq!(words(r#"sh -c 'a | b && "c"'"#), ["sh", "-c", r#"a | b && "c""#]);
        assert_eq!(
            words(r#"e "a b" "say \"x\" \\ \n" ''"#),
            ["e", "a b", r#"say "x" \ \n"#, ""]
        );
        assert_eq!(words(r"ls a\ b \' c''d"), ["ls", "a b", "'", "cd"]);
        assert_eq!(
            words("echo $HOME *.rs ~/x ; rm"),
            ["echo", "$HOME", "*.rs", "~/x", ";", "rm"]
        );
    }

    #[test]
    fn a_backslash_at_the_end_of_a_line_joins_it_to_the_next() {
        assert_eq!(
            words("a \\\n  b c\\\nd \"e\\\nf\" 'g\\\nh'"),
            ["a", "b", "cd", "ef", "g\\\nh"]
        );
        for (text, joined_up) in [
            ("a \\\n  b", "a   b"),
            ("a \\\r\n  b", "a   b"),
            ("a \\\r  b\\\n", "a   b"),
            // The backslash before it is itself quoted: the line ends here.
            ("a\\\\\nb", "a\\\\\nb"),
            ("a\\ b\\", "a\\ b\\"),
        ] {
            assert_eq!(joined(text), joined_up, "{text:?}");
        }
    }

    #[test]
    fn a_line_that_cannot_be_split_says_why() {
        for (text, why) in [
            ("", "no program"),
            ("   ", "no program"),
            ("a 'b", "' is not closed"),
            ("a \"b", "\" is not closed"),
            ("a \"b\\", "\" is not closed"),
            ("a \\", "after the last"),
        ] {
            let error = split(text).unwrap_err().to_string();
            assert!(error.contains(why), "{text:?}: {error}");
        }
    }

    #[test]
    fn a_shown_command_is_read_as_the_words_it_has() {
        let argv: Vec<String> = ["sh", "-c", "npm run dev; it's", "", "--port=8080"]
            .map(String::from)
            .into();
        let line = shown(&argv);
        assert_eq!(line, r"sh -c 'npm run dev; it'\''s' '' --port=8080");
        assert_eq!(words(&line), argv, "it splits back into them");
    }

    #[test]
    fn nothing_hides_in_a_shown_command() {
        let argv = vec!["a\nb".to_string(), "x\u{202e}y\u{1b}[2J".into()];
        assert_eq!(shown(&argv), r"'a\nb' 'x\u{202e}y\u{1b}[2J'");
    }

    /// Fillers that count as letters, blanks that are not the space, marks and tags: each would let a layout show
    /// another command than the one it runs.
    #[test]
    fn what_takes_no_room_or_looks_blank_is_spelled_out() {
        for c in [
            '\u{ad}',
            '\u{34f}',
            '\u{61c}',
            '\u{115f}',
            '\u{1160}',
            '\u{17b4}',
            '\u{180e}',
            '\u{200b}',
            '\u{2800}',
            '\u{3164}',
            '\u{301}',
            '\u{fe0f}',
            '\u{ffa0}',
            '\u{fff9}',
            '\u{1d173}',
            '\u{e0041}',
            '\u{e0100}',
            '\u{a0}',
            '\u{2003}',
            '\u{3000}',
            '\u{85}',
        ] {
            let spelled: String = c.escape_default().collect();
            let argv = vec![format!("echo{c}"), format!("a{c}b")];
            assert_eq!(shown(&argv), format!("'echo{spelled}' 'a{spelled}b'"), "{c:?}");
        }
    }

    #[test]
    fn a_word_of_other_letters_than_ascii_is_quoted_and_left_as_it_is() {
        let argv = vec!["echo".to_string(), "perché".into(), "中 文".into()];
        assert_eq!(shown(&argv), "echo 'perché' '中 文'");
    }

    #[test]
    fn a_command_is_called_by_its_program_or_its_agent() {
        let of = |program: &str, agent: Option<&str>| CommandLine {
            argv: vec![program.into(), "x".into()],
            agent: agent.map(String::from),
        };
        assert_eq!(of("npm", None).label(), "npm");
        assert_eq!(of("/usr/bin/python3", None).label(), "python3");
        assert_eq!(of("./scripts/dev.sh", None).label(), "dev.sh");
        assert_eq!(of("/usr/bin/aider", Some("helper")).label(), "helper");
    }

    #[test]
    fn a_command_has_a_program_and_a_reasonable_size() {
        let check = |argv: Vec<String>| CommandLine { argv, agent: None }.check();
        assert!(check(vec!["true".into()]).is_ok());
        assert!(check(Vec::new()).is_err());
        assert!(check(vec![String::new(), "x".into()]).is_err());
        assert!(check(vec!["a\0".into()]).is_err());
        assert!(check(vec!["a".into(); WORDS_MAX]).is_ok());
        assert!(check(vec!["a".into(); WORDS_MAX + 1]).is_err());
        assert!(check(vec!["a".repeat(BYTES_MAX + 1)]).is_err());
    }
}
