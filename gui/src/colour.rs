//! What colour a cell has in pixels: a terminal supplies its own palette, and so does this window.

use ratatui::buffer::Cell;
use ratatui::style::{Color, Modifier};

/// The background, a shade under the darkest surface of the deck's own theme.
pub const GROUND: u32 = 0x0013_1519;
/// Text that asks for no colour.
pub const INK: u32 = 0x00dc_dee3;
/// The cursor of the focused pane.
pub const CURSOR: u32 = 0x00e6_e6e6;
/// Behind selected text.
pub const SELECTED: u32 = 0x0034_4a6b;

/// The sixteen named colours: as far apart as the palette of the deck's cards, and all legible on [`GROUND`].
const NAMED: [u32; 16] = [
    0x002a_2e35,
    0x00ea_6962,
    0x007c_c98f,
    0x00e3_b35c,
    0x0074_a5f2,
    0x00bd_8cf0,
    0x005c_c5cc,
    0x00c8_ccd4,
    0x006f_7682,
    0x00ff_8a85,
    0x009c_e6b0,
    0x00ff_d182,
    0x00a0_c4ff,
    0x00d8_b4ff,
    0x0090_e6ea,
    0x00f6_f7f9,
];

/// A colour in 24 bits, or `default` for the terminal's own.
fn rgb(colour: Color, default: u32) -> u32 {
    let named = |i: usize| NAMED[i];
    match colour {
        Color::Reset => default,
        Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
        Color::Indexed(i) => indexed(i),
        Color::Black => named(0),
        Color::Red => named(1),
        Color::Green => named(2),
        Color::Yellow => named(3),
        Color::Blue => named(4),
        Color::Magenta => named(5),
        Color::Cyan => named(6),
        // ratatui calls number 7 grey, and 15 white.
        Color::Gray => named(7),
        Color::DarkGray => named(8),
        Color::LightRed => named(9),
        Color::LightGreen => named(10),
        Color::LightYellow => named(11),
        Color::LightBlue => named(12),
        Color::LightMagenta => named(13),
        Color::LightCyan => named(14),
        Color::White => named(15),
    }
}

/// The xterm palette: the named ones, a cube of 6 by 6 by 6, and a ramp of 24 greys.
fn indexed(i: u8) -> u32 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match i {
        0..=15 => NAMED[usize::from(i)],
        16..=231 => {
            let i = usize::from(i - 16);
            u32::from_be_bytes([0, LEVELS[i / 36], LEVELS[i / 6 % 6], LEVELS[i % 6]])
        }
        _ => {
            let grey = 8 + 10 * (i - 232);
            u32::from_be_bytes([0, grey, grey, grey])
        }
    }
}

/// The colours of the text and of the background of `cell`, with reverse, dim and hidden already in them.
pub fn of(cell: &Cell) -> (u32, u32) {
    let (mut fg, mut bg) = (rgb(cell.fg, INK), rgb(cell.bg, GROUND));
    if cell.modifier.contains(Modifier::REVERSED) {
        (fg, bg) = (bg, fg);
    }
    if cell.modifier.contains(Modifier::HIDDEN) {
        fg = bg;
    } else if cell.modifier.contains(Modifier::DIM) {
        fg = mix(bg, fg, 150);
    }
    (fg, bg)
}

/// `over` laid on `under` with an opacity of `alpha` in 255.
pub fn mix(under: u32, over: u32, alpha: u8) -> u32 {
    let alpha = u32::from(alpha);
    let channel = |shift: u32| {
        let (u, o) = ((under >> shift) & 0xff, (over >> shift) & 0xff);
        ((u * (255 - alpha) + o * alpha + 127) / 255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_colour_a_program_can_name_has_a_value() {
        assert_eq!(rgb(Color::Rgb(1, 2, 3), 0), 0x0001_0203);
        assert_eq!(rgb(Color::Reset, 7), 7);
        assert_eq!(rgb(Color::Red, 0), rgb(Color::Indexed(1), 0));
        assert_eq!(rgb(Color::Gray, 0), rgb(Color::Indexed(7), 0));
        assert_eq!(rgb(Color::White, 0), rgb(Color::Indexed(15), 0));
        assert_eq!(indexed(16), 0);
        assert_eq!(indexed(196), 0x00ff_0000);
        assert_eq!(indexed(231), 0x00ff_ffff);
        assert_eq!(indexed(232), 0x0008_0808);
        assert_eq!(indexed(255), 0x00ee_eeee);
    }

    #[test]
    fn reverse_and_hidden_and_dim_are_colours() {
        let mut cell = Cell::default();
        assert_eq!(of(&cell), (INK, GROUND));
        cell.modifier = Modifier::REVERSED;
        assert_eq!(of(&cell), (GROUND, INK));
        cell.modifier = Modifier::HIDDEN;
        assert_eq!(of(&cell), (GROUND, GROUND));
        cell.modifier = Modifier::DIM;
        let (fg, _) = of(&cell);
        assert!(fg != INK && fg != GROUND);
    }

    #[test]
    fn mixing_goes_from_one_colour_to_the_other() {
        assert_eq!(mix(0x0010_2030, 0x00a0_b0c0, 0), 0x0010_2030);
        assert_eq!(mix(0x0010_2030, 0x00a0_b0c0, 255), 0x00a0_b0c0);
        assert_eq!(mix(0, 0x00ff_ffff, 128), 0x0080_8080);
    }
}
