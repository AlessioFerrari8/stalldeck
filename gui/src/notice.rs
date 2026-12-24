//! What stands in the window while there is no daemon to show: that it is being looked for, or why it is gone.
//! A deck in a terminal says that where it was started from, and a window has only itself.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use stalldeck::ui::theme;

/// The widest the text gets, in cells.
const WIDTH: u16 = 76;

/// Draws `why` over the middle of the frame, with what `became` of the panes. Only a line while it is
/// `attaching`: most often that is over before anybody can read it. `again` says whether another try can be made.
pub fn render(f: &mut Frame, why: &str, became: Option<&str>, attaching: bool, again: bool) {
    let area = f.area();
    if attaching {
        let line = Line::from(Span::styled(why, theme::muted())).centered();
        let middle = Rect::new(area.x, area.y + area.height / 2, area.width, 1).intersection(area);
        f.render_widget(Clear, middle);
        f.render_widget(line, middle);
        return;
    }
    let width = WIDTH.min(area.width);
    // Without the borders and the padding.
    let room = usize::from(width.saturating_sub(6)).max(1);
    let written = |text: &str, style: Style| {
        wrapped(text, room)
            .into_iter()
            .map(move |line| Line::styled(line, style))
    };
    let mut lines: Vec<Line> = written(why, Style::new()).collect();
    if let Some(became) = became {
        lines.push(Line::default());
        lines.extend(written(became, theme::muted()));
    }
    let key =
        |key: &'static str, what: &'static str| [Span::styled(key, theme::bold()), Span::styled(what, theme::muted())];
    let retry = again.then(|| key("r", " try again    "));
    let keys = retry.into_iter().chain([key("q", " close the window")]);
    lines.extend([Line::default(), Line::from_iter(keys.flatten())]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::muted())
        .title(Span::styled(" Not connected ", theme::loud(theme::t().bad)))
        .padding(Padding::symmetric(2, 1));
    let height = lines.len() as u16 + 4;
    let place = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
    .intersection(area);
    f.render_widget(Clear, place);
    f.render_widget(Paragraph::new(lines).block(block), place);
}

/// `text` in lines of `room` characters at most, broken between words where one ends in time: a path need not.
fn wrapped(text: &str, room: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut length = 0;
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        if length > 0 && length + 1 + word.len() > room {
            length = 0;
        }
        while word.len() > room {
            let rest = word.split_off(room);
            lines.push(word.iter().collect());
            word = rest;
        }
        match lines.last_mut().filter(|_| length > 0) {
            Some(line) => {
                line.push(' ');
                length += 1 + word.len();
                line.extend(word);
            }
            None => {
                length = word.len();
                lines.push(word.into_iter().collect());
            }
        }
    }
    lines.retain(|line| !line.is_empty());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn seen(size: (u16, u16), why: &str, became: Option<&str>, attaching: bool) -> String {
        let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
        terminal.draw(|f| render(f, why, became, attaching, true)).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn a_reason_is_read_whole_with_what_to_do() {
        let why = "the daemon speaks protocol 3 and this program 4: ".repeat(4) + "end it with kill 4242";
        let text = seen((100, 30), &why, Some("the programs in its panes were hung up"), false);
        for part in ["Not connected", "4242", "were hung up", "r try again", "q close"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // However small the window is.
        seen((10, 3), &why, None, false);
        seen((1, 1), &why, None, true);
    }

    #[test]
    fn nothing_is_offered_that_cannot_be_done() {
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|f| render(f, "cannot find the program stalldeck", None, false, false))
            .unwrap();
        let text = terminal.backend().to_string();
        assert!(
            text.contains("cannot find the program") && text.contains("q close"),
            "{text}"
        );
        assert!(!text.contains("try again"), "{text}");
    }

    #[test]
    fn lines_are_broken_between_words() {
        assert_eq!(wrapped("one two three", 7), ["one two", "three"]);
        assert_eq!(wrapped("a /very/long/path b", 6), ["a", "/very/", "long/p", "ath b"]);
        assert_eq!(wrapped("exactly", 7), ["exactly"]);
        assert!(wrapped("", 7).is_empty());
    }

    #[test]
    fn no_alarm_is_raised_while_it_attaches() {
        let text = seen((60, 9), "starting…", None, true);
        assert!(text.contains("starting…") && !text.contains("Not connected"), "{text}");
    }
}
