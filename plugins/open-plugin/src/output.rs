//! Styled or plain line output for print mode.

use std::io::{self, Write};

use bmux_terminal::QueueableCommand as _;
use bmux_terminal::style::{
    Attribute, Color as TerminalColor, ResetColor, SetAttribute, SetBackgroundColor,
    SetForegroundColor,
};
use bmux_tui::prelude::{Color, Line, Modifier, Style};

pub fn write_lines(writer: &mut impl Write, lines: &[Line], styled: bool) -> io::Result<()> {
    let result = if styled {
        write_styled_lines(writer, lines)
    } else {
        write_plain_lines(writer, lines)
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

fn write_plain_lines(writer: &mut impl Write, lines: &[Line]) -> io::Result<()> {
    for line in lines {
        for span in &line.spans {
            writer.write_all(span.content.as_bytes())?;
        }
        writer.write_all(b"\n")?;
    }
    writer.flush()
}

fn write_styled_lines(writer: &mut impl Write, lines: &[Line]) -> io::Result<()> {
    for line in lines {
        let mut active_style = Style::new();
        for span in &line.spans {
            if span.style != active_style {
                queue_style(writer, span.style)?;
                active_style = span.style;
            }
            writer.write_all(span.content.as_bytes())?;
        }
        if active_style != Style::new() {
            queue_reset(writer)?;
        }
        writer.write_all(b"\n")?;
    }
    writer.flush()
}

fn queue_style(writer: &mut impl Write, style: Style) -> io::Result<()> {
    queue_reset(writer)?;
    if let Some(foreground) = style.fg {
        writer.queue(SetForegroundColor(to_terminal_color(foreground)))?;
    }
    if let Some(background) = style.bg {
        writer.queue(SetBackgroundColor(to_terminal_color(background)))?;
    }
    for (modifier, attribute) in [
        (Modifier::BOLD, Attribute::Bold),
        (Modifier::DIM, Attribute::Dim),
        (Modifier::ITALIC, Attribute::Italic),
        (Modifier::UNDERLINE, Attribute::Underlined),
        (Modifier::SLOW_BLINK, Attribute::SlowBlink),
        (Modifier::REVERSED, Attribute::Reverse),
        (Modifier::HIDDEN, Attribute::Hidden),
        (Modifier::CROSSED_OUT, Attribute::CrossedOut),
    ] {
        if style.modifiers.contains(modifier) {
            writer.queue(SetAttribute(attribute))?;
        }
    }
    Ok(())
}

fn queue_reset(writer: &mut impl Write) -> io::Result<()> {
    writer.queue(SetAttribute(Attribute::Reset))?;
    writer.queue(ResetColor)?;
    Ok(())
}

const fn to_terminal_color(color: Color) -> TerminalColor {
    match color {
        Color::Default => TerminalColor::Reset,
        Color::Black => TerminalColor::Black,
        Color::Red => TerminalColor::DarkRed,
        Color::Green => TerminalColor::DarkGreen,
        Color::Yellow => TerminalColor::DarkYellow,
        Color::Blue => TerminalColor::DarkBlue,
        Color::Magenta => TerminalColor::DarkMagenta,
        Color::Cyan => TerminalColor::DarkCyan,
        Color::White => TerminalColor::Grey,
        Color::BrightBlack => TerminalColor::DarkGrey,
        Color::BrightRed => TerminalColor::Red,
        Color::BrightGreen => TerminalColor::Green,
        Color::BrightYellow => TerminalColor::Yellow,
        Color::BrightBlue => TerminalColor::Blue,
        Color::BrightMagenta => TerminalColor::Magenta,
        Color::BrightCyan => TerminalColor::Cyan,
        Color::BrightWhite => TerminalColor::White,
        Color::Indexed(index) => TerminalColor::AnsiValue(index),
        Color::Rgb(red, green, blue) => TerminalColor::Rgb {
            r: red,
            g: green,
            b: blue,
        },
    }
}
