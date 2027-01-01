//! What reaches the terminal. Names, errors and logs come from the server, and logs from whatever an
//! app cares to write, so no control character of theirs gets through.

use serde_json::Value;
use std::io::Write;

/// Characters that only steer a terminal: controls, and those that turn the direction of text.
fn steers(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Text with line breaks and tabs and nothing else that steers; with `colours`, colours stay too.
pub fn clean(text: &str, colours: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            // Progress bars rewrite their line with this; here each state gets a line.
            '\r' if chars.peek() != Some(&'\n') => out.push('\n'),
            '\u{1b}' => match chars.next_if(|c| matches!(c, '[' | ']')) {
                Some('[') => {
                    let mut parameters = String::new();
                    while let Some(c) = chars.next_if(|c| matches!(c, ' '..='?')) {
                        parameters.push(c);
                    }
                    // `m` sets colours. Everything else moves, erases or reports.
                    let end = chars.next_if(|c| matches!(c, '@'..='~'));
                    if colours && end == Some('m') && parameters.bytes().all(|b| b.is_ascii_digit() || b == b';' || b == b':') {
                        out.push_str(&format!("\u{1b}[{parameters}m"));
                    }
                }
                // A command to the terminal itself, such as its title or the clipboard: to its end.
                Some(_) => while chars.next_if(|c| *c != '\u{7}' && *c != '\u{1b}' && *c != '\n').is_some() {},
                None => {}
            },
            c if steers(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// A name, message or value that belongs on one line.
pub fn line(text: &str) -> String {
    clean(text, false).replace(['\n', '\t'], " ")
}

/// Write to standard output. False if nobody is reading any more, as after `| head`.
pub fn print(text: &str) -> bool {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes()).and_then(|()| out.flush()).is_ok()
}

/// One JSON value on one line. JSON escapes the first 32 control characters by itself; the others
/// that a terminal might obey are escaped here.
pub fn json_line(value: &Value) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len() + 1);
    for c in text.chars() {
        if steers(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out.push('\n');
    out
}

pub fn print_json(value: &Value) -> bool {
    print(&json_line(value))
}
