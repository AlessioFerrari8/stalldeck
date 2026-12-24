//! What a program says of itself with `OSC 7501`, the Program Status Protocol
//! (<https://www.superlogical.com/rex/docs/build/program-status>, revision 0.4; spec §3.4): a set of records, one
//! per id, of which the deck shows one state per pane.
//!
//! Everything here comes from the output of a program, which `cat` of any file is: every text is bounded, what
//! breaks a limit of the protocol is dropped whole, and nothing of a report is ever written back.

/// The answer to `OSC 7501 ; ?`, without what ends it: the long form, with the states and kinds read here. The
/// short form is the question itself, and a terminal that echoes what is written to it would be answered for
/// good.
pub const ANSWER: &str = "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";

/// The most records a pane keeps; the one updated longest ago makes room.
pub const RECORDS_MAX: usize = 64;

/// The longest message that is kept, in characters: a line of the list shows far less.
const MSG_KEPT: usize = 200;

/// The limits of the protocol, in bytes.
const KEY_MAX: usize = 16;
const APP_MAX: usize = 32;
const ID_MAX: usize = 128;
const SEGMENT_MAX: usize = 32;
const LEVELS_MAX: usize = 8;
const MSG_MAX: (usize, usize) = (2732, 2048);
const TITLE_MAX: (usize, usize) = (256, 192);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

/// What a blocked program needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Permission,
    Question,
    Auth,
}

/// What a terminal shows of its records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub state: State,
    /// Of a blocked one, when it says.
    pub need: Option<Need>,
    /// Its message, shown as [`shown`] shows a text; empty without one.
    pub msg: String,
}

/// The records of one terminal.
#[derive(Debug, Default)]
pub struct Records {
    /// By id, the root record under the empty one; the one updated longest ago comes first.
    records: Vec<(String, Told)>,
}

/// Whether the body of an `OSC 7501` asks if the protocol is supported. Nothing may follow the `?`: with more
/// it is an answer, stalldeck's own come back among others.
pub fn is_query(body: &[u8]) -> bool {
    body == b"?"
}

/// What a report asks to be done.
enum Report {
    Put(Told),
    Clear,
}

/// The id, empty for the root record, and what is to be done with it. `None` for a report to be ignored.
fn parse(body: &[u8]) -> Option<(&str, Report)> {
    let (mut state, mut kind, mut id, mut app, mut title, mut msg) = (None, None, None, None, None, None);
    for pair in body.split(|&b| b == b':') {
        let Some(at) = pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (key, value) = (pair[..at].trim_ascii(), pair[at + 1..].trim_ascii());
        if key.len() > KEY_MAX {
            return None;
        }
        let is_value = |b: &u8| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(b);
        if !value.iter().all(is_value) {
            continue;
        }
        // Of a key that repeats the last one wins; one that is not known is how the protocol grows.
        let slot = match key {
            b"state" => &mut state,
            b"kind" => &mut kind,
            b"id" => &mut id,
            b"app" => &mut app,
            b"title" => &mut title,
            b"msg" => &mut msg,
            _ => continue,
        };
        *slot = Some(value);
    }
    let id = match id {
        // Falling back to the root would let a wrong id overwrite it.
        Some(id) => std::str::from_utf8(id).ok().filter(|id| is_id(id))?,
        None => "",
    };
    if app.is_some_and(|app| app.len() > APP_MAX) {
        return None;
    }
    // The title is not shown, and a report with a wrong one is as wrong as with a wrong message.
    if title.is_some() {
        text(title, TITLE_MAX)?;
    }
    let msg = text(msg, MSG_MAX)?;
    let state = match state? {
        b"idle" => State::Idle,
        b"working" => State::Working,
        b"done" => State::Done,
        b"blocked" => State::Blocked,
        b"error" => State::Error,
        b"clear" => return Some((id, Report::Clear)),
        _ => return None,
    };
    let need = kind.filter(|_| state == State::Blocked).and_then(|kind| match kind {
        b"permission" => Some(Need::Permission),
        b"question" => Some(Need::Question),
        b"auth" => Some(Need::Auth),
        _ => None,
    });
    let msg = shown(&msg, MSG_KEPT);
    Some((id, Report::Put(Told { state, need, msg })))
}

fn is_id(id: &str) -> bool {
    let segment = |s: &str| {
        (1..=SEGMENT_MAX).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
    };
    id.len() <= ID_MAX && id.split('/').count() <= LEVELS_MAX && id.split('/').all(segment)
}

/// A free-text value, empty when there is none. `None` when it breaks the protocol: over a limit, not base64 of
/// UTF-8, or with a control character.
fn text(value: Option<&[u8]>, (encoded, decoded): (usize, usize)) -> Option<String> {
    let value = value.unwrap_or_default();
    if value.len() > encoded {
        return None;
    }
    let text = String::from_utf8(base64(value)?).ok()?;
    (text.len() <= decoded && !text.chars().any(char::is_control)).then_some(text)
}

impl Records {
    /// Takes the body of a report.
    pub fn report(&mut self, body: &[u8]) {
        let Some((id, report)) = parse(body) else {
            return;
        };
        match report {
            // The root record is the parent of all.
            Report::Clear if id.is_empty() => self.clear(),
            Report::Clear => self.records.retain(|(other, _)| {
                let beneath = other.strip_prefix(id);
                !beneath.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }),
            Report::Put(told) => {
                self.records.retain(|(other, _)| other != id);
                if self.records.len() == RECORDS_MAX {
                    self.records.remove(0);
                }
                self.records.push((id.to_string(), told));
            }
        }
    }

    /// The program is gone or a new prompt of the shell has begun: what was under way is not any more.
    pub fn at_prompt(&mut self) {
        self.records
            .retain(|(_, told)| matches!(told.state, State::Done | State::Error));
    }

    /// What was done or had failed is over too: another command has begun, or the user has seen it and gone on.
    pub fn forget_ended(&mut self) {
        self.records
            .retain(|(_, told)| !matches!(told.state, State::Done | State::Error));
    }

    /// A full reset of the terminal.
    pub fn clear(&mut self) {
        self.records.clear();
    }

    /// The one state of the pane: whoever asks first, then whoever works, then what the program says of itself.
    pub fn told(&self) -> Option<Told> {
        let root = || self.records.iter().find(|(id, _)| id.is_empty()).map(|(_, told)| told);
        let any = |state: State| {
            let latest = || {
                self.records
                    .iter()
                    .rev()
                    .map(|(_, told)| told)
                    .find(|t| t.state == state)
            };
            root().filter(|t| t.state == state).or_else(latest)
        };
        any(State::Blocked)
            .or_else(|| any(State::Working))
            .or_else(root)
            .or_else(|| self.records.last().map(|(_, told)| told))
            .cloned()
    }
}

/// `text` as it can be shown outside a terminal's grid: one line of at most `max` characters, without controls
/// and without the invisible characters that change the direction of text.
pub fn shown(text: &str, max: usize) -> String {
    // The marks and overrides of text direction, and what else takes no room and says nothing. The joiners stay:
    // emoji are made with them.
    let hidden = |c: char| {
        matches!(
            c,
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{feff}'
        ) || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}')
            || matches!(c, '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
    };
    let spaced: String = text
        .chars()
        .filter(|&c| !hidden(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    crate::model::clip(&spaced, max)
}

/// Standard base64 with its padding.
pub fn to_base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut all = [0; 3];
        all[..chunk.len()].copy_from_slice(chunk);
        let n = u32::from_be_bytes([0, all[0], all[1], all[2]]);
        for i in 0..4 {
            let digit = DIGITS[(n >> (18 - 6 * i)) as usize & 63];
            out.push(if i <= chunk.len() { char::from(digit) } else { '=' });
        }
    }
    out
}

/// Standard base64, the padding optional; `None` for what is not that.
pub fn base64(text: &[u8]) -> Option<Vec<u8>> {
    let bare = match text {
        [bare @ .., b'=', b'='] | [bare @ .., b'='] if text.len().is_multiple_of(4) => bare,
        bare => bare,
    };
    if bare.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bare.len() / 4 * 3 + 2);
    let (mut bits, mut have) = (0u32, 0);
    for &digit in bare {
        let value = match digit {
            b'A'..=b'Z' => digit - b'A',
            b'a'..=b'z' => digit - b'a' + 26,
            b'0'..=b'9' => digit - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        (bits, have) = (bits << 6 | u32::from(value), have + 6);
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// As a program encodes a text.
    pub use super::to_base64 as encode;

    #[test]
    fn base64_is_written_as_everybody_writes_it() {
        // The vectors of RFC 4648.
        for (text, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(to_base64(text.as_bytes()), want, "{text}");
        }
        assert_eq!(to_base64(&[0xfb, 0xff, 0xbf]), "+/+/");
    }

    fn told(state: State, need: Option<Need>, msg: &str) -> Option<Told> {
        Some(Told {
            state,
            need,
            msg: msg.into(),
        })
    }

    fn after(reports: &[&str]) -> Option<Told> {
        let mut records = Records::default();
        for report in reports {
            records.report(report.as_bytes());
        }
        records.told()
    }

    #[test]
    fn base64_is_read_with_and_without_its_padding() {
        for text in ["", "a", "ab", "abc", "abcd", "Apply 3 to add?"] {
            let encoded = encode(text.as_bytes());
            assert_eq!(
                base64(encoded.as_bytes()).as_deref(),
                Some(text.as_bytes()),
                "{encoded}"
            );
            let bare = encoded.trim_end_matches('=');
            assert_eq!(base64(bare.as_bytes()).as_deref(), Some(text.as_bytes()), "{bare}");
        }
        for wrong in ["a", "ab=c", "ab!d", "abc==", "ab===", "a b"] {
            assert_eq!(base64(wrong.as_bytes()), None, "{wrong}");
        }
    }

    #[test]
    fn the_query_is_told_from_a_report() {
        assert!(is_query(b"?"));
        assert!(!is_query(b"?:states=idle"), "that is an answer");
        assert!(!is_query(b"state=idle"));
        assert!(!is_query(b"??"));
    }

    #[test]
    fn a_report_says_the_state_what_it_needs_and_why() {
        let msg = encode("Apply 3 to add?".as_bytes());
        let report = format!("state=blocked:kind=permission:app=terraform:msg={msg}");
        let want = told(State::Blocked, Some(Need::Permission), "Apply 3 to add?");
        assert_eq!(after(&[&report]), want);
        assert_eq!(
            after(&[" state = working : progress=40 "]),
            told(State::Working, None, "")
        );
        assert_eq!(
            after(&["state=done:x=1:flag:=2:bad key=1:state2=1"]),
            told(State::Done, None, "")
        );
        assert_eq!(after(&["state=error"]), told(State::Error, None, ""));
        // A repeated key: the last wins. A kind that is not known is none, and only the blocked have one.
        assert_eq!(after(&["state=working:state=idle"]), told(State::Idle, None, ""));
        assert_eq!(after(&["state=blocked:kind=coffee"]), told(State::Blocked, None, ""));
        assert_eq!(after(&["state=working:kind=auth"]), told(State::Working, None, ""));
    }

    #[test]
    fn what_has_no_state_that_is_known_is_ignored() {
        for report in ["", "msg=aGk=", "state=sleeping", "state=", "kind=auth"] {
            assert_eq!(after(&[report]), None, "{report:?}");
            assert_eq!(
                after(&["state=working", report]),
                told(State::Working, None, ""),
                "{report:?}"
            );
        }
    }

    #[test]
    fn a_report_that_breaks_a_limit_or_its_text_is_dropped_whole() {
        let msg = |text: &[u8]| format!("state=idle:msg={}", encode(text));
        let id = |id: &str| format!("state=idle:id={id}");
        for report in [
            msg(&[b'x'; 2049]),
            msg(b"two\nlines"),
            msg("c1 \u{9b}".as_bytes()),
            msg(&[0xff, 0xfe]),
            "state=idle:msg=ab=c".into(),
            "state=idle:msg=a".into(),
            format!("state=idle:title={}", encode(&[b'x'; 193])),
            format!("state=idle:title={}", encode(b"a\tb")),
            format!("state=idle:app={}", "a".repeat(33)),
            format!("state=idle:{}=1", "k".repeat(17)),
            id(&"a".repeat(33)),
            id("a/b/c/d/e/f/g/h/i"),
            id("a//b"),
            id(""),
            id("a,b"),
        ] {
            assert_eq!(
                after(&["state=working", &report]),
                told(State::Working, None, ""),
                "{report}"
            );
        }
        // Just within them.
        assert_eq!(after(&[&msg(&[b'x'; 2048])]).map(|t| t.state), Some(State::Idle));
        assert_eq!(after(&[&id("a/b/c/d/e/f/g/h")]).map(|t| t.state), Some(State::Idle));
    }

    #[test]
    fn a_message_is_kept_short_and_without_what_turns_text_around() {
        let msg = encode(format!("a\u{202e}b\u{2066}c {}", "x".repeat(300)).as_bytes());
        let got = after(&[&format!("state=idle:msg={msg}")]).unwrap().msg;
        assert!(got.starts_with("abc xx") && got.ends_with('…'), "{got}");
        assert_eq!(got.chars().count(), 200);
    }

    #[test]
    fn who_is_blocked_comes_first_then_who_works() {
        let child = |state: &str, id: &str| format!("state={state}:id={id}");
        let working = "state=working";
        assert_eq!(
            after(&["state=idle", &child("working", "w")]),
            told(State::Working, None, "")
        );
        assert_eq!(
            after(&[working, &child("blocked", "w")]).map(|t| t.state),
            Some(State::Blocked)
        );
        assert_eq!(after(&[working, &child("done", "w")]), told(State::Working, None, ""));
        assert_eq!(after(&["state=done", &child("idle", "w")]), told(State::Done, None, ""));
        assert_eq!(after(&[&child("error", "w")]), told(State::Error, None, ""));
        // Of two that are blocked the root says why, and else the last that reported.
        let why = |id: &str, msg: &str| format!("state=blocked{id}:msg={}", encode(msg.as_bytes()));
        let both = [why("", "root"), why(":id=w", "child")];
        assert_eq!(after(&[&both[0], &both[1]]).map(|t| t.msg), Some("root".into()));
        let two = [why(":id=a", "first"), why(":id=b", "last")];
        assert_eq!(after(&[&two[0], &two[1]]).map(|t| t.msg), Some("last".into()));
    }

    #[test]
    fn clearing_takes_the_record_and_all_beneath_it() {
        let all = [
            "state=idle",
            "state=working:id=a",
            "state=blocked:id=a/b",
            "state=done:id=ab",
        ];
        let cleared = |clear: &str| {
            let mut reports = all.to_vec();
            reports.push(clear);
            after(&reports).map(|t| t.state)
        };
        assert_eq!(cleared("state=clear:id=a/b"), Some(State::Working));
        assert_eq!(cleared("state=clear:id=a"), Some(State::Idle));
        assert_eq!(cleared("state=clear"), None);
        assert_eq!(
            cleared("state=clear:id=a//"),
            Some(State::Blocked),
            "a wrong id clears nothing"
        );
    }

    #[test]
    fn a_new_prompt_keeps_only_what_is_to_be_looked_at() {
        for (state, kept) in [
            ("idle", false),
            ("working", false),
            ("blocked", false),
            ("done", true),
            ("error", true),
        ] {
            let mut records = Records::default();
            records.report(format!("state={state}").as_bytes());
            records.at_prompt();
            assert_eq!(records.told().is_some(), kept, "{state}");
            records.clear();
            assert_eq!(records.told(), None, "a full reset takes all");
        }
    }

    #[test]
    fn no_more_than_the_cap_of_records_is_kept() {
        let mut records = Records::default();
        records.report(b"state=blocked:id=first");
        for i in 0..RECORDS_MAX * 3 {
            records.report(format!("state=idle:id=r{i}").as_bytes());
        }
        assert_eq!(records.records.len(), RECORDS_MAX);
        assert_eq!(
            records.told().map(|t| t.state),
            Some(State::Idle),
            "the oldest made room"
        );
    }
}
