//! The text subtitle formats Jellyfin converts between. Cues keep the number and the words of
//! their file, and each writer translates the styling it knows.

use serde_json::json;
use std::{borrow::Cow, fmt::Write};

const TICKS_PER_MS: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Srt,
    Vtt,
    Ass,
    Ssa,
    Ttml,
    Json,
}

impl Format {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "srt" | "subrip" => Self::Srt,
            "vtt" | "webvtt" => Self::Vtt,
            "ass" => Self::Ass,
            "ssa" => Self::Ssa,
            "ttml" => Self::Ttml,
            "json" | "js" => Self::Json,
            _ => return None,
        })
    }
}

/// The part of a track a client asks for, in ticks. An `end` of zero keeps the rest of it.
#[derive(Clone, Copy, Default)]
pub struct Window {
    pub start: i64,
    pub end: i64,
    pub copy_timestamps: bool,
}

#[derive(Debug, PartialEq)]
struct Cue {
    number: i64,
    start: i64,
    end: i64,
    text: String,
}

/// Converts a track, or answers `None` when no cue can be read from it.
pub fn convert(text: &str, from: Format, to: Format, window: Window) -> Option<String> {
    let text = text.trim_start_matches('\u{feff}');
    let mut cues = match from {
        Format::Srt => read_srt(text),
        Format::Vtt => read_vtt(text),
        Format::Ass | Format::Ssa => read_ass(text),
        Format::Ttml | Format::Json => return None,
    };
    if cues.is_empty() {
        return None;
    }
    // A cue across a boundary stays whole, so a player that loads two segments shows it once.
    cues.retain(|cue| {
        (cue.start >= window.start || cue.end >= window.start)
            && (window.end <= 0 || cue.start <= window.end)
    });
    if !window.copy_timestamps {
        for cue in &mut cues {
            cue.start = (cue.start - window.start).max(0);
            cue.end = (cue.end - window.start).max(0);
        }
    }
    Some(match to {
        Format::Srt => write_srt(&cues),
        Format::Vtt => write_vtt(&cues),
        Format::Ass => write_ass(&cues),
        Format::Ssa => write_ssa(&cues),
        Format::Ttml => write_ttml(&cues),
        Format::Json => write_json(&cues),
    })
}

/// `h:mm:ss,fff` or `mm:ss.fff` in ticks. `unit` is the value of the last field in milliseconds.
pub(super) fn clock(text: &str, unit: i64) -> Option<i64> {
    let fields: Vec<i64> = text
        .trim()
        .split([':', ',', '.'])
        .map(|field| {
            field
                .parse()
                .ok()
                .filter(|value| (0..100_000).contains(value))
        })
        .collect::<Option<_>>()?;
    let (hours, minutes, seconds, fraction) = match fields[..] {
        [minutes, seconds, fraction] => (0, minutes, seconds, fraction),
        [hours, minutes, seconds, fraction] => (hours, minutes, seconds, fraction),
        _ => return None,
    };
    Some((((hours * 60 + minutes) * 60 + seconds) * 1000 + fraction * unit) * TICKS_PER_MS)
}

fn interval(line: &str) -> Option<(i64, i64)> {
    let (start, end) = line.split_once("-->")?;
    Some((clock(start, 1)?, clock(end.split_whitespace().next()?, 1)?))
}

/// The lines of each cue: where its times stand, and the text up to the next times.
fn timed<'text>(lines: &[&'text str]) -> Vec<(usize, i64, i64, Vec<&'text str>)> {
    let starts: Vec<(usize, i64, i64)> = (0..lines.len())
        .filter_map(|line| interval(lines[line]).map(|(start, end)| (line, start, end)))
        .collect();
    (0..starts.len())
        .map(|at| {
            let (line, start, end) = starts[at];
            let stop = starts.get(at + 1).map_or(lines.len(), |next| next.0);
            (line, start, end, lines[line + 1..stop].to_vec())
        })
        .collect()
}

fn body(lines: &[&str]) -> String {
    lines.join("\n").trim_matches('\n').trim_end().to_owned()
}

fn is_number(line: &str) -> bool {
    line.trim().parse::<i64>().is_ok()
}

fn read_srt(text: &str) -> Vec<Cue> {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let cues = timed(&lines);
    let count = cues.len();
    let mut cues: Vec<(Option<i64>, Cue)> = cues
        .into_iter()
        .enumerate()
        .map(|(at, (line, start, end, mut words))| {
            // The last line before the next times is the number of the next cue.
            if at + 1 < count && words.last().is_some_and(|line| is_number(line)) {
                words.pop();
            }
            let number = line
                .checked_sub(1)
                .and_then(|n| lines[n].trim().parse().ok());
            let text = body(&words);
            (
                number,
                Cue {
                    number: 0,
                    start,
                    end,
                    text,
                },
            )
        })
        .collect();
    let numbered = cues.iter().all(|(number, _)| number.is_some());
    for (at, (number, cue)) in cues.iter_mut().enumerate() {
        cue.number = number.filter(|_| numbered).unwrap_or(at as i64 + 1);
    }
    cues.into_iter().map(|(_, cue)| cue).collect()
}

fn read_vtt(text: &str) -> Vec<Cue> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let shift = lines.get(1).map_or(0, |line| timestamp_map(line));
    let cues = timed(&lines);
    let count = cues.len();
    cues.into_iter()
        .enumerate()
        .map(|(at, (line, start, end, mut words))| {
            // A line between the blank line and the next times names the next cue.
            if at + 1 < count
                && let [.., before, name] = words[..]
                && (before.is_empty() || is_number(name))
            {
                words.pop();
            }
            if let Some(note) = words.windows(2).position(|pair| {
                pair[0].is_empty() && (pair[1] == "NOTE" || pair[1].starts_with("NOTE "))
            }) {
                words.truncate(note);
            }
            let words = body(&words)
                .replace("&gt;", ">")
                .replace("&lt;", "<")
                .replace("&amp;", "&");
            Cue {
                number: at as i64 + 1,
                start: start + shift,
                end: end + shift,
                text: format!("{}{}", placement(lines[line]), single_spaced(&words)),
            }
        })
        .collect()
}

/// How far an HLS segment's `X-TIMESTAMP-MAP` moves its cues.
fn timestamp_map(line: &str) -> i64 {
    let Some(fields) = line.strip_prefix("X-TIMESTAMP-MAP=") else {
        return 0;
    };
    let mut local = 0;
    let mut stream = 0;
    for field in fields.split(',') {
        let field = field.trim();
        if let Some(time) = field.strip_prefix("LOCAL:") {
            local = clock(time, 1).unwrap_or(0);
        } else if let Some(pts) = field.strip_prefix("MPEGTS:") {
            stream = pts
                .trim()
                .parse::<i64>()
                .map_or(0, |pts| pts.saturating_mul(1000) / 9);
        }
    }
    // More than 25 hours is a clock without a usable origin.
    Some(stream - local)
        .filter(|shift| (0..90_000 * 10_000_000).contains(shift))
        .unwrap_or(0)
}

fn single_spaced(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for letter in text.chars() {
        if letter != ' ' || !output.ends_with([' ', '\n']) {
            output.push(letter);
        }
    }
    output
}

/// The ASS alignment closest to the `line` and `position` settings of a WebVTT cue.
fn placement(settings: &str) -> &'static str {
    let setting = |name: &str| {
        let value = settings
            .split_whitespace()
            .find_map(|part| part.strip_prefix(name))?;
        let value = value.split(',').next()?;
        let percent = value.strip_suffix('%');
        Some((
            percent.unwrap_or(value).parse::<f64>().ok()?,
            percent.is_some(),
        ))
    };
    let column = match setting("position:") {
        Some((at, true)) if at < 25.0 => 0,
        Some((at, true)) if at > 75.0 => 2,
        _ => 1,
    };
    let row = match setting("line:") {
        Some((at, true)) if at < 25.0 => 2,
        Some((at, true)) if at < 75.0 => 1,
        Some((at, false)) if (0.0..=7.0).contains(&at) => 2,
        Some((at, false)) if at > 7.0 && at < 11.0 => 1,
        _ => 0,
    };
    [
        ["{\\an1}", "", "{\\an3}"],
        ["{\\an4}", "{\\an5}", "{\\an6}"],
        ["{\\an7}", "{\\an8}", "{\\an9}"],
    ][row][column]
}

fn read_ass(text: &str) -> Vec<Cue> {
    let mut columns: Vec<String> = Vec::new();
    let mut events = false;
    let mut cues = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with('[') {
            events = line.trim_end().eq_ignore_ascii_case("[events]");
            continue;
        }
        let Some((kind, values)) = line.split_once(':').filter(|_| events) else {
            continue;
        };
        match kind.to_ascii_lowercase().as_str() {
            "format" => {
                columns = values
                    .split(',')
                    .map(|name| name.trim().to_ascii_lowercase())
                    .collect();
            }
            "dialogue" | "dialog" | "comment" => {
                // The text comes last and may hold commas itself.
                let values: Vec<&str> = values.splitn(columns.len().max(1), ',').collect();
                let field = |name: &str| {
                    let column = columns.iter().position(|column| column == name)?;
                    values.get(column).copied()
                };
                if let (Some(start), Some(end), Some(text)) = (
                    field("start").and_then(|time| clock(time, 10)),
                    field("end").and_then(|time| clock(time, 10)),
                    field("text"),
                ) {
                    cues.push(Cue {
                        number: cues.len() as i64 + 1,
                        start,
                        end,
                        text: text.replace("\\N", "\n").replace("\\n", "\n"),
                    });
                }
            }
            _ => {}
        }
    }
    cues
}

pub(super) fn stamp(ticks: i64, separator: char) -> String {
    let ms = ticks / TICKS_PER_MS;
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// `h:mm:ss.cc`, whose hundredths SSA cuts off and ASS rounds.
fn short_stamp(ticks: i64, round: bool) -> String {
    let hundredths = (ticks / TICKS_PER_MS + if round { 5 } else { 0 }) / 10;
    format!(
        "{}:{:02}:{:02}.{:02}",
        hundredths / 360_000,
        hundredths / 6000 % 60,
        hundredths / 100 % 60,
        hundredths % 100
    )
}

fn write_srt(cues: &[Cue]) -> String {
    let mut output = String::new();
    for cue in cues {
        let (start, end) = (stamp(cue.start, ','), stamp(cue.end, ','));
        write!(
            output,
            "{}\n{start} --> {end}\n{}\n\n",
            cue.number, cue.text
        )
        .unwrap();
    }
    format!("{}\n\n", output.trim())
}

fn write_json(cues: &[Cue]) -> String {
    let events: Vec<_> = cues
        .iter()
        .map(|cue| {
            json!({
                "Id":cue.number.to_string(),"Text":cue.text,
                "StartPositionTicks":cue.start,"EndPositionTicks":cue.end
            })
        })
        .collect();
    json!({ "TrackEvents": events }).to_string()
}

fn write_vtt(cues: &[Cue]) -> String {
    let mut output = String::from("WEBVTT\n\n");
    for cue in cues {
        let (start, end) = (stamp(cue.start, '.'), stamp(cue.end, '.'));
        let place = match cue
            .text
            .strip_prefix("{\\an")
            .and_then(|text| text.chars().next())
        {
            Some('1') => " position:20%",
            Some('3') => " position:80%",
            Some('4') => " position:20% line:50%",
            Some('5') => " line:50%",
            Some('6') => " position:80% line:50%",
            Some('7') => " position:20% line:20%",
            Some('8') => " line:20%",
            Some('9') => " position:80% line:20%",
            _ => "",
        };
        let mut words = without_overrides(&cue.text);
        while words.contains("\n\n") {
            words = words.replace("\n\n", "\n");
        }
        let words = vtt_colors(&words);
        let words = escape_vtt(&words);
        write!(output, "{start} --> {end}{place}\n{words}\n\n").unwrap();
    }
    output.trim().to_owned()
}

/// Drops `{\...}` override blocks and resolves the escapes of ASS text.
fn without_overrides(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    let mut opening = "{\\";
    while let Some(at) = rest.find(opening)
        && let Some(length) = rest[at..].find('}')
    {
        output.push_str(&rest[..at]);
        rest = &rest[at + length + 1..];
        // After a first block every later brace is taken for one too.
        opening = "{";
    }
    output.push_str(rest);
    output
        .replace("\\n", "\n")
        .replace("\\N", "\n")
        .replace("\\h", " ")
}

/// WebVTT has colour classes instead of `<font color>`.
fn vtt_colors(text: &str) -> String {
    const CLASSES: [(&str, [i32; 3]); 8] = [
        ("white", [255, 255, 255]),
        ("lime", [0, 255, 0]),
        ("cyan", [0, 255, 255]),
        ("red", [255, 0, 0]),
        ("yellow", [255, 255, 0]),
        ("magenta", [255, 0, 255]),
        ("blue", [0, 0, 255]),
        ("black", [0, 0, 0]),
    ];
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<font color=") {
        let (before, tag) = rest.split_at(at);
        let Some(end) = tag.find('>') else { break };
        let color = tag["<font color=".len()..end].trim_matches('"');
        output.push_str(before);
        if let Some(hex) = color.strip_prefix('#')
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            let near = CLASSES.iter().find(|(_, class)| {
                hex.len() == 6
                    && (0..3).all(|at| {
                        let part = i32::from_str_radix(&hex[at * 2..at * 2 + 2], 16).unwrap_or(-99);
                        (part - class[at]).abs() <= 25
                    })
            });
            match near {
                Some((name, _)) => write!(output, "<c.{name}>").unwrap(),
                None => write!(output, "<c.color{hex}>").unwrap(),
            }
        } else if !color.is_empty() && color.bytes().all(|byte| byte.is_ascii_lowercase()) {
            write!(output, "<c.{color}>").unwrap();
        } else {
            output.push_str(&tag[..=end]);
        }
        rest = &tag[end + 1..];
    }
    output.push_str(rest);
    output.replace("</font>", "</c>")
}

/// Escapes what is neither a WebVTT tag nor an entity.
fn escape_vtt(text: &str) -> Cow<'_, str> {
    if !text.contains(['<', '>', '&']) {
        return text.into();
    }
    let starts = |rest: &str, names: &[&str]| {
        names.iter().any(|name| {
            rest.get(..name.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(name))
        })
    };
    let entity = |rest: &str| {
        starts(rest, &["&lrm;", "&amp;"])
            || rest.find(';').is_some_and(|end| {
                (3..=4).contains(&end) && rest[1..end].chars().all(char::is_alphabetic)
            })
    };
    let mut output = String::with_capacity(text.len());
    let mut open = false;
    let mut skip = 0;
    for (at, letter) in text.char_indices() {
        let rest = &text[at..];
        match letter {
            _ if at < skip => output.push(letter),
            '<' if starts(rest, &["<i>", "<b>", "<u>", "<c>", "<v>"]) => {
                skip = at + 3;
                output.push(letter);
            }
            '<' if starts(
                rest,
                &[
                    "</", "<ruby", "<font", "<v.", "<v ", "<c.", "<c ", "<lang.", "<lang ",
                ],
            ) =>
            {
                open = true;
                output.push(letter);
            }
            '<' => output.push_str("&lt;"),
            '>' if open => {
                open = false;
                output.push(letter);
            }
            '>' => output.push_str("&gt;"),
            '&' if !entity(rest) => output.push_str("&amp;"),
            _ => output.push(letter),
        }
    }
    output.into()
}

const EVENT_COLUMNS: &str = "Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";

fn write_ass(cues: &[Cue]) -> String {
    let mut output = format!(
        "[Script Info]\n; This is an Advanced Sub Station Alpha v4+ script.\nTitle: untitled\n\
         ScriptType: v4.00+\nPlayDepth: 0\nScaledBorderAndShadow: Yes\n\n[V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, \
         BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, \
         BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,20,&H00FFFFFF,&H0000FFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,\
         1,1,1,2,10,10,10,1\n\n[Events]\nFormat: Layer, {EVENT_COLUMNS}\n"
    );
    for cue in cues {
        let (start, end) = (short_stamp(cue.start, true), short_stamp(cue.end, true));
        let words = overrides(&cue.text);
        writeln!(output, "Dialogue: 0,{start},{end},Default,,0,0,0,,{words}").unwrap();
    }
    output
}

fn write_ssa(cues: &[Cue]) -> String {
    let mut output = format!(
        "[Script Info]\n; This is a Sub Station Alpha v4 script.\nTitle: untitled\n\
         ScriptType: v4.00\nCollisions: Normal\nPlayDepth: 0\n\n[V4 Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, \
         BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
         MarginV, AlphaLevel, Encoding\n\
         Style: Default,Arial,20,16777215,65535,0,0,0,0,1,1,1,2,10,10,10,0,1\n\n\
         [Events]\nFormat: Marked, {EVENT_COLUMNS}\n"
    );
    for cue in cues {
        let (start, end) = (short_stamp(cue.start, false), short_stamp(cue.end, false));
        let words = overrides(&cue.text);
        writeln!(
            output,
            "Dialogue: Marked=0,{start},{end},*Default,NTP,0000,0000,0000,,{words}"
        )
        .unwrap();
    }
    output
}

/// HTML styling as ASS override blocks, on one line.
fn overrides(text: &str) -> String {
    let mut output = text.replace('\n', "\\N");
    for tag in ["i", "u", "b"] {
        output = output
            .replace(&format!("<{tag}>"), &format!("{{\\{tag}1}}"))
            .replace(&format!("</{tag}>"), &format!("{{\\{tag}0}}"));
    }
    while let Some(at) = output.find("<font ")
        && let Some(length) = output[at..].find('>')
    {
        let tag = output[at + 5..at + length].to_owned();
        let mut open = String::new();
        let mut close = String::new();
        for (name, code) in [("color", "c"), ("size", "fs"), ("face", "fn")] {
            let Some(value) = attribute(&tag, name) else {
                continue;
            };
            close.push_str(&format!("{{\\{code}}}"));
            match value
                .strip_prefix('#')
                .filter(|hex| hex.len() == 6 && hex.is_ascii())
            {
                Some(hex) if code == "c" => {
                    let (red, green, blue) = (&hex[..2], &hex[2..4], &hex[4..]);
                    write!(
                        open,
                        "\\c&H{}&",
                        format!("{blue}{green}{red}").to_uppercase()
                    )
                    .unwrap();
                }
                _ if code == "c" => {}
                _ => write!(open, "\\{code}{value}").unwrap(),
            }
        }
        if !open.is_empty() {
            open = format!("{{{open}}}");
        }
        output.replace_range(at..=at + length, &open);
        if let Some(end) = output[at..].find("</font>").map(|end| at + end) {
            let last = end + "</font>".len() == output.len();
            output.replace_range(end..end + "</font>".len(), if last { "" } else { &close });
        }
    }
    output
}

/// An attribute of an HTML start tag, quoted or not.
fn attribute<'tag>(tag: &'tag str, name: &str) -> Option<&'tag str> {
    let at = tag.find(&format!(" {name}="))? + name.len() + 2;
    let value = &tag[at..];
    match value.chars().next()? {
        quote @ ('"' | '\'') => value[1..].split(quote).next(),
        _ => value.split_whitespace().next(),
    }
}

fn write_ttml(cues: &[Cue]) -> String {
    let mut output = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <tt xmlns=\"http://www.w3.org/ns/ttml\" xmlns:ttp=\"http://www.w3.org/ns/ttml#parameter\" \
         ttp:timeBase=\"media\" xmlns:tts=\"http://www.w3.org/ns/ttml#styling\" xml:lang=\"en\" \
         xmlns:ttm=\"http://www.w3.org/ns/ttml#metadata\">\n  <head>\n    <metadata>\n      \
         <ttm:title></ttm:title>\n    </metadata>\n    <styling>\n      \
         <style xml:id=\"s0\" tts:backgroundColor=\"black\" tts:fontStyle=\"normal\" \
         tts:fontSize=\"16px\" tts:fontFamily=\"sansSerif\" tts:color=\"white\" />\n    \
         </styling>\n    <layout>\n",
    );
    for (column, align) in [("Left", "start"), ("Center", "center"), ("Right", "end")] {
        for (row, origin, display) in [
            ("top", 10, "before"),
            ("center", 30, "center"),
            ("bottom", 50, "after"),
        ] {
            writeln!(
                output,
                "      <region tts:extent=\"80% 40%\" tts:origin=\"10% {origin}%\" \
                 tts:displayAlign=\"{display}\" tts:textAlign=\"{align}\" xml:id=\"{row}{column}\" />"
            )
            .unwrap();
        }
    }
    output.push_str("    </layout>\n  </head>\n  <body style=\"s0\">\n    <div>\n");
    for (number, cue) in cues.iter().enumerate() {
        let region = match cue
            .text
            .strip_prefix("{\\an")
            .and_then(|text| text.get(..2))
        {
            Some("1}") => "bottomLeft",
            Some("2}") => "bottomCenter",
            Some("3}") => "bottomRight",
            Some("4}") => "centerLeft",
            Some("5}") => "centerCenter",
            Some("6}") => "centerRight",
            Some("7}") => "topLeft",
            Some("8}") => "topCenter",
            Some("9}") => "topRight",
            _ => "",
        };
        let region = if region.is_empty() {
            String::new()
        } else {
            format!(" region=\"{region}\"")
        };
        writeln!(
            output,
            "      <p begin=\"{}\" xml:id=\"p{number}\" end=\"{}\"{region}>{}</p>",
            stamp(cue.start, '.'),
            stamp(cue.end, '.'),
            ttml_text(&without_overrides(&cue.text))
        )
        .unwrap();
    }
    output.push_str("    </div>\n  </body>\n</tt>");
    output
}

/// Cue text as TTML spans. Tags that do not balance are dropped.
fn ttml_text(text: &str) -> String {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let source = format!(
        "<root>{}</root>",
        text.replace('&', "&amp;").replace('\n', "<br/>")
    );
    let Ok(document) = roxmltree::Document::parse(&source) else {
        return escape(&text.replace(['<', '>'], "")).replace('\n', "<br />");
    };
    fn spans(node: roxmltree::Node, escape: &dyn Fn(&str) -> String, output: &mut String) {
        for child in node.children() {
            if let Some(text) = child.text().filter(|_| child.is_text()) {
                output.push_str(&escape(text));
                continue;
            }
            let style = match child.tag_name().name() {
                "br" => {
                    output.push_str("<br />");
                    continue;
                }
                "i" => " tts:fontStyle=\"italic\"".to_owned(),
                "b" => " tts:fontWeight=\"bold\"".to_owned(),
                "u" => " tts:textDecoration=\"underline\"".to_owned(),
                "font" => [("face", "fontFamily"), ("color", "color")]
                    .iter()
                    .filter_map(|(from, to)| {
                        let value = escape(child.attribute(*from)?).replace('"', "&quot;");
                        Some(format!(" tts:{to}=\"{value}\""))
                    })
                    .collect(),
                _ => {
                    spans(child, escape, output);
                    continue;
                }
            };
            write!(output, "<span{style}>").unwrap();
            spans(child, escape, output);
            output.push_str("</span>");
        }
    }
    let mut output = String::new();
    spans(document.root_element(), &escape, &mut output);
    output
}

/// Text in the encoding of its byte order mark, in UTF-8, or in the Windows code page of
/// Western Europe, which most older files use.
pub fn decode(bytes: Vec<u8>) -> String {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let units = bytes[2..].chunks_exact(2);
        String::from_utf16_lossy(
            &units
                .map(|pair| unit([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        )
    };
    match bytes[..] {
        [0xff, 0xfe, ..] => return utf16(u16::from_le_bytes),
        [0xfe, 0xff, ..] => return utf16(u16::from_be_bytes),
        _ => {}
    }
    String::from_utf8(bytes).unwrap_or_else(|error| {
        const HIGH: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
        let high: Vec<char> = HIGH.chars().collect();
        let letter = |byte: &u8| match byte {
            0x80..=0x9f => high[usize::from(byte - 0x80)],
            _ => char::from(*byte),
        };
        error.as_bytes().iter().map(letter).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRT: &str = "7\r\n00:00:01,000 --> 00:00:02,500\r\n<i>Hello</i>\r\nR&D <now>\r\n\r\n\
                       8\r\n00:00:03,004 --> 00:00:04,000\r\n{\\an8}<font color=\"#fff000\">Up</font>\r\n";

    fn whole(text: &str, from: Format, to: Format) -> String {
        convert(text, from, to, Window::default()).unwrap()
    }

    #[test]
    fn srt_becomes_every_format() {
        assert_eq!(
            whole(SRT, Format::Srt, Format::Vtt),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\n<i>Hello</i>\nR&amp;D &lt;now&gt;\n\n\
             00:00:03.004 --> 00:00:04.000 line:20%\n<c.yellow>Up</c>"
        );
        let ass = whole(SRT, Format::Srt, Format::Ass);
        assert!(ass.contains(
            "Dialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\\i1}Hello{\\i0}\\NR&D <now>\n"
        ));
        let ssa = whole(SRT, Format::Srt, Format::Ssa);
        assert!(ssa.contains("Dialogue: Marked=0,0:00:01.00,0:00:02.50,*Default,NTP,0000"));
        let json: serde_json::Value =
            serde_json::from_str(&whole(SRT, Format::Srt, Format::Json)).unwrap();
        assert_eq!(json["TrackEvents"][0]["Id"], "7");
        assert_eq!(json["TrackEvents"][1]["StartPositionTicks"], 30_040_000);
        let ttml = whole(SRT, Format::Srt, Format::Ttml);
        roxmltree::Document::parse(&ttml).unwrap();
        assert!(ttml.contains("region=\"topCenter\"><span tts:color=\"#fff000\">Up</span></p>"));
    }

    #[test]
    fn a_window_keeps_whole_cues_and_their_numbers() {
        let window = |start, end, copy_timestamps| {
            let window = Window {
                start,
                end,
                copy_timestamps,
            };
            convert(SRT, Format::Srt, Format::Srt, window).unwrap()
        };
        assert!(
            window(20_000_000, 0, false).starts_with("7\n00:00:00,000 --> 00:00:00,500\n<i>Hello")
        );
        assert!(window(0, 20_000_000, true).ends_with("\nR&D <now>\n\n"));
        assert!(window(26_000_000, 0, true).starts_with("8\n00:00:03,004 --> 00:00:04,000\n"));
        assert_eq!(window(90_000_000, 0, false), "\n\n");
    }

    #[test]
    fn webvtt_settings_notes_and_names() {
        let vtt = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\nNOTE hidden\n\n\
                   first\n00:01.000 --> 00:02.000 line:0 align:start\nOne  &amp;  two\n\n\
                   NOTE also hidden\n\nsecond\n00:03.000 --> 00:04.000\nThree\n";
        assert_eq!(
            whole(vtt, Format::Vtt, Format::Srt),
            "1\n00:00:11,000 --> 00:00:12,000\n{\\an8}One & two\n\n\
             2\n00:00:13,000 --> 00:00:14,000\nThree\n\n"
        );
    }

    #[test]
    fn ass_events_keep_their_order_and_styling() {
        let ass = "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Style, Text\n\
                   Dialogue: 0,0:00:05.00,0:00:06.50,Top,{\\i1}Second{\\i0}, with a comma\\NNext\n\
                   Dialogue: 0,0:00:01.25,0:00:02.00,Main,First\n";
        assert_eq!(
            whole(ass, Format::Ass, Format::Srt),
            "1\n00:00:05,000 --> 00:00:06,500\n{\\i1}Second{\\i0}, with a comma\nNext\n\n\
             2\n00:00:01,250 --> 00:00:02,000\nFirst\n\n"
        );
        assert!(whole(ass, Format::Ass, Format::Vtt).contains("\nSecond, with a comma\nNext\n"));
        assert_eq!(
            convert("[Events]", Format::Ass, Format::Srt, Window::default()),
            None
        );
    }

    #[test]
    fn older_encodings_are_read() {
        assert_eq!(decode(b"\x93Ni\xf1o\x94 \x80".to_vec()), "“Niño” €");
        assert_eq!(decode(vec![0xff, 0xfe, b'a', 0, 0xf1, 0]), "añ");
        assert_eq!(decode("ñ".as_bytes().to_vec()), "ñ");
    }
}
