//! A picture of the deck, without a window: for a look at it from a script.

use crate::fonts::{self, Fonts};
use crate::screen::{Grid, Mark, Paper, Screen};
use anyhow::{Context, Result};
use chrono::Utc;
use ratatui::Terminal;
use stalldeck::app::Deck;
use stalldeck::front::{GOODBYE, Way};
use stalldeck::ui;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How long nothing may come before the picture is taken: the programs draw anew at the size they get.
const SETTLED: Duration = Duration::from_millis(400);
/// How long is waited for that at most, with a program that never stops.
const WITHIN: Duration = Duration::from_secs(3);

/// Attaches `deck`, and writes what it looks like in a window of `width` by `height` pixels to `file`.
pub fn take(way: Way, mut deck: Deck, (width, height): (u32, u32), file: &Path) -> Result<()> {
    let (family, points) = fonts::preferred();
    let mut fonts = Fonts::open(&family, points * 96.0 / 72.0)?;
    let grid = Grid::new(width, height, fonts.cell);
    let mut link = way.attach(&mut deck, || false)?.0;
    let cursor = Rc::default();
    let mut terminal = Terminal::new(Paper {
        size: grid.size(),
        cursor: Rc::clone(&cursor),
    })?;
    let mut screen = Screen::default();
    let until = Instant::now() + WITHIN;
    let mut quiet = false;
    while !quiet && Instant::now() < until {
        let seen = way.wake.count();
        let more = deck.exchange(&mut link);
        let frame = terminal.draw(|f| ui::render(f, &mut deck, Utc::now()))?;
        screen.take(frame.buffer, |at| match cursor.get() {
            Some(cursor) if cursor == at => Mark::Cursor { solid: true },
            _ => Mark::None,
        });
        deck.report_view();
        deck.send(&link);
        quiet = !more && !way.wake.wait(seen, Some(Instant::now() + SETTLED));
    }
    let mut pixels = vec![0; (width * height) as usize];
    screen.paint(&mut pixels, &grid, &mut fonts, 0);
    deck.detach(link, GOODBYE);
    write_png(file, &pixels, width, height)
}

pub fn write_png(file: &Path, pixels: &[u32], width: u32, height: u32) -> Result<()> {
    let write = || -> Result<()> {
        let mut encoder = png::Encoder::new(BufWriter::new(File::create(file)?), width, height);
        encoder.set_color(png::ColorType::Rgb);
        let bytes: Vec<u8> = pixels
            .iter()
            .flat_map(|p| p.to_be_bytes().into_iter().skip(1))
            .collect();
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&bytes)?;
        Ok(writer.finish()?)
    };
    write().with_context(|| format!("cannot write {}", file.display()))
}
