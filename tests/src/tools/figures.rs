//! Draws the figures of the README, `benchmarks` and `findings` as SVG from the saved results.

use std::fmt::Write;
use std::process::ExitCode;

use crate::harness::{Json, read, read_text, repository, write};

use super::client_report::{LOADS, OPERATIONS, aggregate, milliseconds, percentile, rounds};

const ORANGE: &str = "#D9581F";

struct Theme {
    page: &'static str,
    ink: &'static str,
    jelly: &'static str,
}

const LIGHT: Theme = Theme { page: "white", ink: "black", jelly: ORANGE };
const DARK: Theme = Theme { page: "#0d1117", ink: "#e6edf3", jelly: "#E8743B" };

/// A drawing whose units are points.
struct Svg {
    theme: Theme,
    size: (f64, f64),
    body: String,
}

impl Svg {
    fn new(width: f64, height: f64, theme: Theme) -> Svg {
        Svg { theme, size: (width, height), body: String::new() }
    }

    fn line(&mut self, from: (f64, f64), to: (f64, f64), color: &str, width: f64) {
        let ((x1, y1), (x2, y2)) = (from, to);
        let line = format!(r#"<line x1="{x1:.2}" y1="{y1:.2}" x2="{x2:.2}" y2="{y2:.2}""#);
        writeln!(self.body, r#"{line} stroke="{color}" stroke-width="{width}"/>"#).unwrap();
    }

    fn text(&mut self, (x, y): (f64, f64), size: f64, anchor: &str, text: &str) {
        writeln!(self.body, r#"<text x="{x:.2}" y="{y:.2}" font-size="{size}" text-anchor="{anchor}">{text}</text>"#)
            .unwrap();
    }

    /// Solid for Jelly, hatched for Jellyfin.
    fn bar(&mut self, (x, y): (f64, f64), (width, height): (f64, f64), jelly: bool) {
        let (page, ink) = (self.theme.page, self.theme.ink);
        let area = format!(r#"<rect x="{x:.2}" y="{y:.2}" width="{width:.2}" height="{height:.2}" stroke="{ink}""#);
        let fills = if jelly { vec![self.theme.jelly] } else { vec![page, "url(#hatch)"] };
        for fill in fills {
            writeln!(self.body, r#"{area} stroke-width=".5" fill="{fill}"/>"#).unwrap();
        }
    }

    fn save(&self, name: &str) {
        let ((width, height), Theme { page, ink, .. }) = (self.size, &self.theme);
        let font = "'STIX Two Text', STIXGeneral, 'Times New Roman', Times, 'Liberation Serif', serif";
        let picture = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{}" height="{}" font-family="{font}" fill="{ink}">
<defs><pattern id="hatch" width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><line x1="0" y1="0" x2="0" y2="5" stroke="{ink}" stroke-width="1"/></pattern></defs>
<rect width="100%" height="100%" fill="{page}"/>
{}</svg>
"#,
            width * 2.0,
            height * 2.0,
            self.body
        );
        write(repository().join(name), picture);
    }
}

/// The plotting area of one panel. Values are linear, or logarithmic along the y axis.
struct Axes {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
    x: (f64, f64),
    y: (f64, f64),
    logarithmic: bool,
}

impl Axes {
    fn at(&self, x: f64, y: f64) -> (f64, f64) {
        let scale = |value: f64| if self.logarithmic { value.log10() } else { value };
        let share = (scale(y) - scale(self.y.0)) / (scale(self.y.1) - scale(self.y.0));
        let across = (x - self.x.0) / (self.x.1 - self.x.0);
        (self.left + across * self.width, self.top + (1.0 - share) * self.height)
    }

    fn title(&self, svg: &mut Svg, title: &str) {
        svg.text((self.left + self.width / 2.0, self.top - 6.0), 9.0, "middle", title);
    }

    /// The two axis lines, with a tick and perhaps a grid line at each value.
    fn frame(&self, svg: &mut Svg, ticks: &[f64], labels: bool, grid: bool) {
        let (ink, bottom) = (svg.theme.ink, self.top + self.height);
        for tick in ticks {
            let (x, y) = self.at(self.x.0, *tick);
            if grid {
                svg.line((x, y), (x + self.width, y), "#dedede", 0.5);
            }
            svg.line((x - 2.5, y), (x, y), ink, 0.6);
            if labels {
                svg.text((x - 5.0, y + 2.6), 8.0, "end", &grouped(*tick));
            }
        }
        svg.line((self.left, self.top), (self.left, bottom), ink, 0.7);
        svg.line((self.left, bottom), (self.left + self.width, bottom), ink, 0.7);
    }

    /// A bar from the bottom of the panel up to `value`.
    fn bar(&self, svg: &mut Svg, x: f64, width: f64, value: f64, jelly: bool) {
        let ((left, top), (right, bottom)) = (self.at(x - width / 2.0, value), self.at(x + width / 2.0, self.y.0));
        svg.bar((left, top), (right - left, bottom - top), jelly);
    }

    /// Orange points joined by a line, one per run.
    fn runs(&self, svg: &mut Svg, values: &[f64]) {
        let points: Vec<_> = values.iter().enumerate().map(|(run, value)| self.at(run as f64 + 1.0, *value)).collect();
        let path: Vec<_> = points.iter().map(|(x, y)| format!("{x:.2},{y:.2}")).collect();
        let path = path.join(" ");
        writeln!(svg.body, r#"<polyline points="{path}" fill="none" stroke="{ORANGE}" stroke-width="1.3"/>"#).unwrap();
        for (x, y) in points {
            let circle = format!(r#"<circle cx="{x:.2}" cy="{y:.2}" r="1.9" fill="{ORANGE}""#);
            writeln!(svg.body, r#"{circle} stroke="black" stroke-width=".45"/>"#).unwrap();
        }
    }

    fn below(&self, svg: &mut Svg, x: f64, line: usize, size: f64, text: &str) {
        let place = self.at(x, self.y.0);
        svg.text((place.0, place.1 + 9.5 + line as f64 * 7.0), size, "middle", text);
    }
}

/// A number with commas between thousands.
fn grouped(value: f64) -> String {
    let text = value.to_string();
    let (whole, fraction) = text.split_once('.').map_or((text.as_str(), None), |(whole, rest)| (whole, Some(rest)));
    let digits: Vec<_> = whole.as_bytes().rchunks(3).rev().map(|part| std::str::from_utf8(part).unwrap()).collect();
    digits.join(",") + &fraction.map_or(String::new(), |rest| format!(".{rest}"))
}

/// One panel per client count, with a shared logarithmic axis. Whiskers span the three rounds.
fn loads(name: &str, label: &str, limits: (f64, f64), ticks: &[f64], key: &str, of: impl Fn(&Json) -> f64) {
    let data = Json::parse(&read(repository().join("benchmarks/clients.json"))).unwrap();
    let pooled = aggregate(&data);
    let mut svg = Svg::new(460.8, 176.4, LIGHT);
    for (panel, clients) in LOADS.into_iter().enumerate() {
        let left = 50.0 + panel as f64 * 138.0;
        let axes =
            Axes { left, top: 18.0, width: 131.0, height: 123.0, x: (-0.55, 3.55), y: limits, logarithmic: true };
        axes.title(&mut svg, &format!("{clients} client{}", if clients > 1 { "s" } else { "" }));
        axes.frame(&mut svg, ticks, panel == 0, true);
        for (x, operation) in OPERATIONS.into_iter().enumerate() {
            let x = x as f64;
            for (side, server) in [(-0.18, "Jelly"), (0.18, "Jellyfin")] {
                let same = |row: &&Json| row["server"] == server && row["clients"] == clients && row["op"] == operation;
                let value = pooled["rows"].iter().find(same).unwrap()[key].float();
                axes.bar(&mut svg, x + side, 0.36, value, server == "Jelly");
                let runs = rounds(&data, server, clients, operation).into_iter().map(&of).chain([value]);
                let (low, high) = runs.fold((value, value), |(low, high), run| (low.min(run), high.max(run)));
                let ((middle, bottom), (_, top)) = (axes.at(x + side, low), axes.at(x + side, high));
                svg.line((middle, bottom), (middle, top), "black", 0.6);
                for y in [bottom, top] {
                    svg.line((middle - 1.6, y), (middle + 1.6, y), "black", 0.6);
                }
            }
            let (first, second) = match operation {
                "search" => ("Title", "search"),
                "detail" => ("Item", "details"),
                "playback" => ("Playback", "info"),
                _ => ("First", "64 KiB"),
            };
            axes.below(&mut svg, x, 0, 7.5, first);
            axes.below(&mut svg, x, 1, 7.5, second);
        }
    }
    for (row, server) in ["Jelly", "Jellyfin"].into_iter().enumerate() {
        let y = 21.0 + row as f64 * 9.0;
        svg.bar((54.0, y), (11.0, 5.5), row == 0);
        svg.text((70.0, y + 5.0), 7.0, "start", server);
    }
    writeln!(
        svg.body,
        r#"<text transform="translate(11 80) rotate(-90)" font-size="8" text-anchor="middle">{label}</text>"#
    )
    .unwrap();
    svg.save(name);
}

struct Run {
    matched: i64,
    total: i64,
    unexplained: i64,
}

impl Run {
    fn rate(&self) -> f64 {
        100.0 * self.matched as f64 / self.total as f64
    }
}

/// The rows of the table in `findings/params.md`.
fn runs() -> Vec<Run> {
    let text = read_text(repository().join("findings/params.md"));
    let table = text.split_once("| Revision |").expect("the table of runs").1.split("\n\n").next().unwrap();
    let run = |line: &str| {
        let line = line.replace(',', "");
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        let number = |index: usize| cells[index].parse::<i64>().unwrap_or_else(|_| panic!("{line}"));
        let run = Run { matched: number(2), total: number(2) + number(4), unexplained: number(5) };
        // The corpus grew from 2,501 to 3,544 cases on December 24.
        assert!([2501, 3544].contains(&run.total) && (0..=number(4)).contains(&run.unexplained), "{line}");
        assert_eq!(cells[3], format!("{:.2}%", run.rate()));
        run
    };
    table.lines().skip(2).map(run).collect()
}

fn parity() {
    let runs = runs();
    let rates: Vec<_> = runs.iter().map(Run::rate).collect();
    let most = runs.iter().map(|run| run.unexplained).max().unwrap() as f64;
    let mut svg = Svg::new(460.8, 154.8, LIGHT);
    let x = (0.4, runs.len() as f64 + 0.6);
    let axes = |left, y, logarithmic| Axes { left, top: 23.0, width: 194.0, height: 99.0, x, y, logarithmic };
    let (left, right) = (axes(28.0, (0.0, 100.0), false), axes(262.0, (10.0, most * 2.4), true));

    left.title(&mut svg, "(a)  Matching responses (%)");
    left.frame(&mut svg, &[0.0, 20.0, 40.0, 60.0, 80.0, 100.0], true, true);
    left.runs(&mut svg, &rates);
    let (first, last) = (left.at(1.0, rates[0]), left.at(rates.len() as f64, *rates.last().unwrap()));
    svg.text((first.0, first.1 + 11.0), 7.0, "start", &format!("{:.2}%", rates[0]));
    svg.text((last.0, last.1 - 5.0), 7.0, "end", &format!("{:.2}%", rates.last().unwrap()));

    right.title(&mut svg, "(b)  Unexplained differences");
    right.frame(&mut svg, &[10.0, 100.0, 1000.0], true, true);
    for (index, run) in runs.iter().enumerate() {
        let number = index as f64 + 1.0;
        if index % 3 == 0 {
            for axes in [&left, &right] {
                axes.below(&mut svg, number, 0, 8.0, &number.to_string());
            }
        }
        if run.unexplained > 0 {
            right.bar(&mut svg, number, 0.68, run.unexplained as f64, false);
        } else {
            // Zero has no bar on a logarithmic scale.
            let (x, y) = right.at(number, 10.0);
            svg.text((x, y - 2.0), 6.7, "middle", "0");
        }
    }
    for axes in [&left, &right] {
        svg.text((axes.left + axes.width / 2.0, 143.0), 8.0, "middle", "Run");
    }
    svg.save("findings/parity.svg");
}

/// How far Jelly is from Jellyfin 12.4. The first totals come from the latest verified runs.
fn progress() {
    let runs = runs();
    let last = runs.last().unwrap();
    let measures = [
        ("API operations", 364, 364),
        ("Web scenarios", 45, 45),
        ("Client replays", 5, 5),
        ("Matching answers", last.matched, last.total),
    ];
    let mut svg = Svg::new(518.4, 136.8, LIGHT);
    let left = Axes {
        left: 82.0,
        top: 19.0,
        width: 199.0,
        height: 90.0,
        x: (0.0, 100.0),
        y: (-0.45, 3.45),
        logarithmic: false,
    };
    left.title(&mut svg, "(a)  Done (%)");
    for (row, (label, done, total)) in measures.into_iter().rev().enumerate() {
        let (share, row) = (100.0 * done as f64 / total as f64, row as f64);
        let ((x, top), (split, bottom)) = (left.at(0.0, row + 0.28), left.at(share, row - 0.28));
        svg.bar((x, top), (split - x, bottom - top), true);
        if done < total {
            svg.bar((split, top), (left.left + left.width - split, bottom - top), false);
        }
        let middle = (top + bottom) / 2.0 + 2.6;
        svg.text((x - 5.0, middle), 8.0, "end", label);
        let count = format!("{}/{}", grouped(done as f64), grouped(total as f64));
        svg.text((left.left + left.width + 3.5, middle), 7.0, "start", &count);
    }
    left.frame(&mut svg, &[], false, false);
    for tick in [0.0, 25.0, 50.0, 75.0, 100.0] {
        left.below(&mut svg, tick, 0, 8.0, &grouped(tick));
    }

    let rates: Vec<_> = runs.iter().map(Run::rate).collect();
    let x = (0.0, runs.len() as f64 + 1.0);
    let right = Axes { left: 356.5, top: 19.0, width: 157.0, height: 90.0, x, y: (0.0, 108.0), logarithmic: false };
    right.title(&mut svg, "(b)  Matching answers (%)");
    right.frame(&mut svg, &[0.0, 20.0, 40.0, 60.0, 80.0, 100.0], true, true);
    let (from, to) = (right.at(x.0, 100.0), right.at(x.1, 100.0));
    writeln!(
        svg.body,
        r#"<path d="M{:.2} {:.2}H{:.2}" stroke="black" stroke-width=".6" stroke-dasharray="3 1.5"/>"#,
        from.0, from.1, to.0
    )
    .unwrap();
    right.runs(&mut svg, &rates);
    for run in (1..=runs.len()).step_by(3) {
        right.below(&mut svg, run as f64, 0, 8.0, &run.to_string());
    }
    let place = right.at(runs.len() as f64, last.rate());
    svg.text((place.0, place.1 + 12.0), 7.0, "end", &format!("{:.2}%", last.rate()));
    svg.text((right.left + right.width / 2.0, 129.0), 8.0, "middle", "Run");
    svg.save("findings/progress.svg");
}

/// The README's speed summary, for light and dark pages.
fn showcase() {
    let load = |name: &str| Json::parse(&read(repository().join("benchmarks").join(name))).unwrap();
    let clients = aggregate(&load("clients.json"));
    let summary = load("2026-12-24/summary.json");
    let search = |server: &str| {
        let same = |row: &&Json| row["server"] == server && row["op"] == "search" && row["clients"] == 8;
        clients["rows"].iter().find(same).unwrap()["p95"].float()
    };
    let median = |phase: &str, metric: &str, server: &str| {
        let wanted = json_row(["small", server, phase, metric]);
        let row = summary["summary"].iter().find(|row| row.pick(&["size", "server", "phase", "metric"]) == wanted);
        row.unwrap()["median"].float()
    };
    let pair = |phase, metric| (median(phase, metric, "rust"), median(phase, metric, "upstream"));
    let measures = [
        ("Search", "ms", (search("Jelly"), search("Jellyfin")), 20.0),
        ("Startup", "s", pair("cold", "restart_to_health_s"), 5.0),
        ("Memory", "MiB", pair("idle", "idle_anon_MiB"), 100.0),
        ("CPU time", "s", pair("warm_api", "cgroup_cpu_s"), 1.0),
    ];
    for (name, theme) in [("light", LIGHT), ("dark", DARK)] {
        let mut svg = Svg::new(518.4, 136.8, theme);
        for (panel, (title, unit, (jelly, jellyfin), step)) in measures.into_iter().enumerate() {
            let y = (0.0, jellyfin * 1.12);
            let left = 26.0 + panel as f64 * 131.5;
            let axes = Axes { left, top: 22.0, width: 95.4, height: 98.0, x: (-0.55, 1.55), y, logarithmic: false };
            axes.title(&mut svg, &format!("({})  {title} ({unit})", ["a", "b", "c", "d"][panel]));
            let ticks: Vec<_> = (0..).map(|tick| f64::from(tick) * step).take_while(|tick| *tick <= y.1).collect();
            axes.frame(&mut svg, &ticks, true, false);
            axes.bar(&mut svg, 0.0, 0.62, jelly, true);
            axes.bar(&mut svg, 1.0, 0.62, jellyfin, false);
            axes.below(&mut svg, 0.0, 0, 8.0, "Jelly");
            axes.below(&mut svg, 1.0, 0, 8.0, "Jellyfin");
            let ratio = jellyfin / jelly;
            let label = if ratio >= 10.0 { format!("{ratio:.0}×") } else { format!("{ratio:.1}×") };
            svg.text(axes.at(0.0, jelly + jellyfin * 0.05), 13.0, "middle", &label);
            if name == "light" {
                println!("{title}: {jelly:.4} against {jellyfin:.4} {unit}, {ratio:.1}x");
            }
        }
        svg.save(&format!("benchmarks/showcase-{name}.svg"));
    }
}

fn json_row([size, server, phase, metric]: [&str; 4]) -> Json {
    crate::json!({"size": size, "server": server, "phase": phase, "metric": metric})
}

pub fn main(_arguments: Vec<String>) -> ExitCode {
    let ms = |round: &Json| percentile(&milliseconds(round), 95);
    loads("benchmarks/latency.svg", "P95 latency (ms)", (0.1, 200.0), &[0.1, 1.0, 10.0, 100.0], "p95", ms);
    let rate = |round: &Json| round["ms"].len() as f64 / round["seconds"].float();
    let ticks = [10.0, 100.0, 1000.0, 10_000.0];
    loads("benchmarks/throughput.svg", "Requests per second", (10.0, 40_000.0), &ticks, "rate", rate);
    parity();
    progress();
    showcase();
    ExitCode::SUCCESS
}
