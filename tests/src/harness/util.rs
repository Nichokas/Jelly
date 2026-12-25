//! Small helpers for files, commands, URLs and waiting. They panic with the path or command that failed.

use std::fmt::Display;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use rand::RngCore;

/// A random URL-safe secret.
pub fn secret() -> String {
    use base64::Engine;
    let mut bytes = [0; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A random id in the form servers send, which no item has.
pub fn random_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The same id with dashes, which servers accept too.
#[track_caller]
pub fn dashed(id: &str) -> String {
    uuid::Uuid::parse_str(id).unwrap_or_else(|error| panic!("{id:?}: {error}")).to_string()
}

/// Percent-encodes everything except unreserved characters and those in `safe`.
pub fn quote_except(text: &str, safe: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let char = byte as char;
        if char.is_ascii_alphanumeric() || "-._~".contains(char) || safe.contains(char) {
            out.push(char);
        } else {
            out += &format!("%{byte:02X}");
        }
    }
    out
}

/// Percent-encodes a path segment or query value. Slashes are encoded too.
pub fn quote(text: &str) -> String {
    quote_except(text, "")
}

/// Decodes percent escapes and, in queries, plus signs.
pub fn unquote_plus(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = bytes.get(index + 1..index + 3).and_then(|hex| std::str::from_utf8(hex).ok());
        match (bytes[index], escape.and_then(|hex| u8::from_str_radix(hex, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                index += 2;
            }
            (b'+', _) => out.push(b' '),
            (byte, _) => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `key=value&key=value` with both sides encoded.
pub fn query<K: Display, V: Display>(pairs: impl IntoIterator<Item = (K, V)>) -> String {
    let encode = |(key, value): (K, V)| {
        let form = |text: String| quote(&text).replace("%20", "+");
        format!("{}={}", form(key.to_string()), form(value.to_string()))
    };
    pairs.into_iter().map(encode).collect::<Vec<_>>().join("&")
}

/// Splits a query into decoded pairs.
pub fn parse_query(text: &str) -> Vec<(String, String)> {
    let split = |part: &str| {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        (unquote_plus(key), unquote_plus(value))
    };
    text.split('&').filter(|part| !part.is_empty()).map(split).collect()
}

/// Resolves a link in a playlist against the playlist's own URL.
pub fn join_url(base: &str, link: &str) -> String {
    if link.starts_with('/') {
        return link.into();
    }
    let path = base.split('?').next().unwrap_or("");
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    format!("{folder}/{link}")
}

/// A loopback port that was free a moment ago.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").and_then(|socket| socket.local_addr()).expect("a loopback port").port()
}

/// Polls until `probe` returns a value. Fails the test after `limit`.
#[track_caller]
pub fn wait_for<T>(limit: Duration, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out after {limit:?} waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Polls until `probe` is true.
#[track_caller]
pub fn wait_until(limit: Duration, what: &str, mut probe: impl FnMut() -> bool) {
    wait_for(limit, what, || probe().then_some(()))
}

pub fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

pub fn millis(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

pub fn pause(milliseconds: u64) {
    std::thread::sleep(millis(milliseconds));
}

/// Runs a command, feeds it `input` and returns its output. Fails the test on a non-zero exit.
#[track_caller]
pub fn output(command: &mut Command, input: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let name = format!("{command:?}");
    let command = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap_or_else(|error| panic!("{name}: {error}"));
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let done = std::thread::scope(|scope| {
        // The command may stop reading early, so a broken pipe is not a failure.
        scope.spawn(move || stdin.write_all(input));
        child.wait_with_output().expect("the command can be awaited")
    });
    assert!(done.status.success(), "{name}: {}\n{}", done.status, String::from_utf8_lossy(&done.stderr));
    done.stdout
}

/// Runs a command to completion. Fails the test on a non-zero exit.
#[track_caller]
pub fn run(command: &mut Command) {
    output(command, b"");
}

#[track_caller]
fn file<T>(path: &Path, result: std::io::Result<T>) -> T {
    result.unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Creates a directory and its parents.
#[track_caller]
pub fn mkdir(path: impl AsRef<Path>) -> PathBuf {
    file(path.as_ref(), std::fs::create_dir_all(&path));
    path.as_ref().to_path_buf()
}

#[track_caller]
pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    file(path.as_ref(), std::fs::write(&path, contents));
}

/// Writes a script that can be run.
#[track_caller]
pub fn write_executable(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;
    write(&path, contents);
    file(path.as_ref(), std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)));
}

#[track_caller]
pub fn read(path: impl AsRef<Path>) -> Vec<u8> {
    file(path.as_ref(), std::fs::read(&path))
}

#[track_caller]
pub fn read_text(path: impl AsRef<Path>) -> String {
    file(path.as_ref(), std::fs::read_to_string(&path))
}

#[track_caller]
pub fn remove(path: impl AsRef<Path>) {
    file(path.as_ref(), std::fs::remove_file(&path));
}

#[track_caller]
pub fn remove_dir(path: impl AsRef<Path>) {
    file(path.as_ref(), std::fs::remove_dir_all(&path));
}

#[track_caller]
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    file(from.as_ref(), std::fs::rename(&from, &to));
}

#[track_caller]
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    file(to.as_ref(), std::fs::copy(&from, &to));
}

/// Makes `link` another name for the file `original`.
#[track_caller]
pub fn hard_link(original: impl AsRef<Path>, link: impl AsRef<Path>) {
    file(link.as_ref(), std::fs::hard_link(&original, &link));
}

#[track_caller]
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    file(link.as_ref(), std::os::unix::fs::symlink(&target, &link));
}

/// The names in a directory, sorted.
#[track_caller]
pub fn listdir(path: impl AsRef<Path>) -> Vec<String> {
    let entries = file(path.as_ref(), std::fs::read_dir(&path));
    let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[track_caller]
pub fn modified(path: impl AsRef<Path>) -> SystemTime {
    file(path.as_ref(), std::fs::metadata(&path).and_then(|data| data.modified()))
}

#[track_caller]
pub fn set_modified(path: impl AsRef<Path>, time: SystemTime) {
    let open = std::fs::File::open(&path);
    file(path.as_ref(), open.and_then(|handle| handle.set_modified(time)));
}

/// The file name without its last extension.
#[track_caller]
pub fn stem(path: impl AsRef<Path>) -> String {
    path.as_ref().file_stem().and_then(|name| name.to_str()).expect("a UTF-8 file name").into()
}

/// The repository root.
pub fn repository() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("tests/ is inside the repository")
}

/// Opens a test database read-write. Close it before the server that uses it starts.
#[track_caller]
pub fn database(path: impl AsRef<Path>) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(&path).unwrap_or_else(|error| panic!("{}: {error}", path.as_ref().display()));
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db
}

/// Parses the date-times that servers send. They must be RFC 3339, and jiff alone takes looser forms.
#[track_caller]
pub fn parse_time(text: &str) -> jiff::Timestamp {
    let form = r"^\d{4}-\d\d-\d\d[Tt ]\d\d:\d\d:\d\d(\.\d+)?([Zz]|[+-]\d\d:\d\d)$";
    assert!(regex::Regex::new(form).unwrap().is_match(text), "{text:?} is not RFC 3339");
    text.parse().unwrap_or_else(|error| panic!("{text:?}: {error}"))
}

/// `2026-12-21T16:13:24.214578400+00:00`
pub fn rfc3339(time: jiff::Timestamp) -> String {
    time.strftime("%Y-%m-%dT%H:%M:%S%.9f+00:00").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_must_be_rfc_3339() {
        let time = parse_time("2026-12-21T18:13:24.2145784+02:00");
        assert_eq!(rfc3339(time), "2026-12-21T16:13:24.214578400+00:00");
        assert_eq!(parse_time(&rfc3339(time)), time);
        for loose in ["2026-12-21T16:13Z", "2026-12-21T16:13:24", "20261221T161324Z", "2026-12-21T16:13:24+02"] {
            assert!(std::panic::catch_unwind(|| parse_time(loose)).is_err(), "{loose}");
        }
    }

    #[test]
    fn queries_round_trip() {
        let pairs = [("a b", "é+&="), ("c", "1/2")];
        let text = query(pairs);
        assert_eq!(text, "a+b=%C3%A9%2B%26%3D&c=1%2F2");
        assert_eq!(parse_query(&text), pairs.map(|(key, value)| (key.to_string(), value.to_string())));
        assert_eq!(unquote_plus("100%"), "100%");
    }
}
