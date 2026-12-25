//! Reads what processes use from `/proc`.

use std::collections::BTreeMap;

use crate::harness::Json;
use crate::json;

pub struct Row {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
    pub state: char,
    pub cpu_ticks: i64,
}

fn row(pid: u32) -> Option<Row> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name may contain spaces and parentheses, but the last parenthesis ends it.
    let (head, rest) = stat.rsplit_once(") ")?;
    let fields: Vec<_> = rest.split(' ').collect();
    let number = |index: usize| fields.get(index)?.parse::<i64>().ok();
    Some(Row {
        pid,
        parent: number(1)? as u32,
        name: head.split_once('(')?.1.into(),
        state: fields[0].chars().next()?,
        cpu_ticks: number(11)? + number(12)?,
    })
}

/// Every process on the machine.
pub fn all() -> Vec<Row> {
    let entries = std::fs::read_dir("/proc").expect("/proc is mounted");
    entries.flatten().filter_map(|entry| row(entry.file_name().to_str()?.parse().ok()?)).collect()
}

/// A number from `/proc/PID/status`, such as `VmRSS`.
pub fn status(pid: u32, key: &str) -> Option<i64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let value = status.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?;
    value.split_whitespace().next()?.parse().ok()
}

/// Resident memory in KiB, or 0 once the process has ended.
pub fn rss(pid: u32) -> i64 {
    status(pid, "VmRSS").unwrap_or(0)
}

/// Memory in KiB that no file backs, from `/proc/PID/smaps_rollup`.
pub fn anonymous(pid: u32) -> Option<i64> {
    let map = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let value = map.lines().find_map(|line| line.strip_prefix("Anonymous:"))?;
    value.split_whitespace().next()?.parse().ok()
}

/// Resident memory of a process and everything it started, in KiB.
pub fn tree_rss(root: u32) -> i64 {
    let mut children = BTreeMap::<u32, Vec<u32>>::new();
    for row in all() {
        children.entry(row.parent).or_default().push(row.pid);
    }
    let mut total = 0;
    let mut waiting = vec![root];
    while let Some(pid) = waiting.pop() {
        total += rss(pid);
        waiting.extend(children.remove(&pid).unwrap_or_default());
    }
    total
}

/// What a server and its FFmpeg children use now. Values are null once it has ended.
pub fn sample(pid: u32) -> Json {
    let mut children: Vec<_> = all()
        .into_iter()
        .filter(|row| row.parent == pid && row.name.starts_with("ffmpeg"))
        .map(|row| row.state)
        .collect();
    children.sort();
    let descriptors = std::fs::read_dir(format!("/proc/{pid}/fd")).map(|entries| entries.count()).ok();
    json!({"rss_kib": status(pid, "VmRSS"), "threads": status(pid, "Threads"), "fd_count": descriptors,
        "cpu_ticks": row(pid).map(|row| row.cpu_ticks), "ffmpeg_children": children.len(),
        "ffmpeg_states": String::from_iter(children)})
}
