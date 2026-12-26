//! Finds and downloads subtitles through the REST API of opensubtitles.com.
//!
//! Jelly's `src/plugins/subtitles.rs` and `src/plugins/runtime.rs` describe the interface.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const API: &str = "api.opensubtitles.com";
/// Jelly allows four requests in one call.
const MAX_PAGES: u32 = 4;
const PAGE: usize = 50;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Settings {
    api_key: String,
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct Input<T> {
    configuration: Settings,
    state: String,
    #[serde(flatten)]
    request: T,
}

/// How `search` and `fetch` look from outside.
#[cfg(any(test, target_arch = "wasm32"))]
type Function = fn(&[u8], &Http) -> Vec<u8>;

/// What Jelly keeps for the next call.
#[derive(Default, Deserialize, Serialize)]
struct State {
    token: Option<String>,
    /// The server that the account uses.
    host: Option<String>,
    /// The last known quota.
    quota: String,
}

#[derive(Deserialize)]
struct Language {
    code: String,
    short: String,
}

#[derive(Deserialize)]
struct Search {
    language: Language,
    video: Video,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Video {
    kind: String,
    title: String,
    year: Option<i64>,
    season: Option<i64>,
    episode: Option<i64>,
    series: Option<String>,
    imdb: Option<String>,
    tmdb: Option<String>,
    series_imdb: Option<String>,
    series_tmdb: Option<String>,
    hash: Option<String>,
}

#[derive(Deserialize)]
struct Fetch {
    id: String,
}

#[derive(Debug, Serialize)]
struct Subtitle {
    id: String,
    name: String,
    forced: bool,
    hearing_impaired: bool,
    hash_match: bool,
}

/// Sends a request, see Jelly's `runtime.rs`.
pub type Http<'a> = dyn Fn(Value) -> Response + 'a;

#[derive(Deserialize)]
pub struct Response {
    /// 0 when the server could not be reached.
    status: u16,
    body: String,
}

impl Response {
    fn json<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_str(&self.body)
            .map_err(|_| "OpenSubtitles sent an answer that this plugin does not know.".to_owned())
    }

    /// An expired token can also give 406, which otherwise means that the quota is used up, or 500.
    fn rejects_session(&self) -> bool {
        self.status == 401 || (self.status != 200 && self.body.to_lowercase().contains("invalid token"))
    }

    /// Why a request failed, in words for the administrator.
    fn problem(&self) -> String {
        match self.status {
            0 => "OpenSubtitles could not be reached.".into(),
            401 | 403 => "OpenSubtitles rejected the API key or the account.".into(),
            406 => {
                #[derive(Deserialize)]
                struct Refusal {
                    message: String,
                }
                let reason = self.json::<Refusal>().map(|refusal| refusal.message);
                format!("OpenSubtitles refused the download: {}", reason.unwrap_or_default())
            }
            429 => "OpenSubtitles received too many requests. Try again in a moment.".into(),
            status => format!("OpenSubtitles answered with error {status}."),
        }
    }
}

/// The codes that OpenSubtitles uses for a language. It splits some into regions.
fn languages(language: &Language) -> &str {
    match language.short.as_str() {
        "az" => "az-az,az-zb",
        "es" => "ea,es",
        "nb" | "nn" => "no",
        "pt" => "pt-br,pt-pt",
        "zh" => "zh-ca,zh-cn,zh-tw",
        "" => &language.code,
        short => short,
    }
}

fn encoded(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~,".contains(&byte) {
            encoded.push(byte as char);
        } else if byte == b' ' {
            encoded.push('+');
        } else {
            encoded += &format!("%{byte:02x}");
        }
    }
    encoded
}

/// IMDb ids go without their prefix and leading zeros.
fn number(id: &Option<String>) -> Option<String> {
    let digits = id.as_deref()?.trim_start_matches("tt");
    digits.parse::<u64>().ok().filter(|&id| id > 0).map(|id| id.to_string())
}

/// The query of a search. The API redirects unless the parameters are sorted, in lowercase and with `+` for spaces.
fn query(language: &Language, video: &Video, page: u32) -> String {
    let mut parameters = vec![("languages", languages(language).to_owned())];
    let episode = video.kind == "Episode";
    let numbered = video.season.zip(video.episode);
    let (own_imdb, own_tmdb) = (number(&video.imdb), number(&video.tmdb));
    let (series_imdb, series_tmdb) = (number(&video.series_imdb), number(&video.series_tmdb));
    let series = match (series_imdb, series_tmdb) {
        (Some(id), _) => Some(("parent_imdb_id", id)),
        (_, Some(id)) => Some(("parent_tmdb_id", id)),
        _ => None,
    };
    let own = match (own_imdb, own_tmdb) {
        (Some(id), _) => Some(("imdb_id", id)),
        (_, Some(id)) => Some(("tmdb_id", id)),
        _ => None,
    };
    if let (true, Some(series), Some((season, episode))) = (episode, series, numbered) {
        parameters.push(series);
        parameters.push(("season_number", season.to_string()));
        parameters.push(("episode_number", episode.to_string()));
    } else if let Some(own) = own {
        parameters.push(own);
    } else {
        let title = video.series.as_ref().filter(|_| episode).unwrap_or(&video.title);
        parameters.push(("query", title.to_lowercase()));
        if episode || video.kind == "Movie" {
            parameters.push(("type", video.kind.to_lowercase()));
        }
        if let (true, Some((season, episode))) = (episode, numbered) {
            parameters.push(("season_number", season.to_string()));
            parameters.push(("episode_number", episode.to_string()));
        } else if let Some(year) = video.year {
            parameters.push(("year", year.to_string()));
        }
    }
    if let Some(hash) = &video.hash {
        parameters.push(("moviehash", hash.to_lowercase()));
    }
    if page > 1 {
        parameters.push(("page", page.to_string()));
    }
    parameters.sort();
    let parameters: Vec<_> = parameters.iter().map(|(name, value)| format!("{name}={}", encoded(value))).collect();
    parameters.join("&")
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    attributes: Attributes,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Attributes {
    language: Option<String>,
    release: Option<String>,
    files: Vec<File>,
    foreign_parts_only: Option<bool>,
    hearing_impaired: Option<bool>,
    moviehash_match: Option<bool>,
    ai_translated: Option<bool>,
    machine_translated: Option<bool>,
}

#[derive(Deserialize)]
struct File {
    file_id: u64,
    file_name: Option<String>,
}

/// The offers of a search. Exact matches come first and automatic translations last.
fn offers(rows: Vec<Row>) -> Vec<Subtitle> {
    let mut offers: Vec<_> = rows
        .into_iter()
        .filter_map(|Row { attributes: row }| {
            // Several files are the parts of a film on several discs.
            let [file] = &row.files[..] else { return None };
            let automatic = row.ai_translated == Some(true) || row.machine_translated == Some(true);
            let mut name = [&row.release, &file.file_name]
                .into_iter()
                .flatten()
                .find(|name| !name.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| file.file_id.to_string());
            if let Some(region) = row.language.as_ref().filter(|code| code.contains('-')) {
                name += &format!(" ({region})");
            }
            if automatic {
                name += " (automatic translation)";
            }
            let hash_match = row.moviehash_match == Some(true);
            let subtitle = Subtitle {
                id: file.file_id.to_string(),
                name,
                forced: row.foreign_parts_only == Some(true),
                hearing_impaired: row.hearing_impaired == Some(true),
                hash_match,
            };
            Some(((automatic, !hash_match), subtitle))
        })
        .collect();
    offers.sort_by_key(|(rank, _)| *rank);
    offers.into_iter().map(|(_, subtitle)| subtitle).collect()
}

struct Client<'a> {
    settings: &'a Settings,
    state: State,
    http: &'a Http<'a>,
}

impl Client<'_> {
    fn send(&self, url: String, body: Option<Value>) -> Response {
        let mut request = json!({"url": url, "headers": {
            "Accept": "application/json", "Api-Key": self.settings.api_key.trim()}});
        if let Some(token) = &self.state.token {
            request["headers"]["Authorization"] = json!(format!("Bearer {token}"));
        }
        if let Some(body) = body {
            request["method"] = json!("POST");
            request["body"] = body;
        }
        (self.http)(request)
    }

    /// The server for searches and downloads. Each account is told its own.
    fn host(&self) -> &str {
        self.state.host.as_deref().unwrap_or(API)
    }

    fn find(&mut self, request: &Search) -> Result<Vec<Row>, String> {
        let ask = |client: &Self, number| {
            let query = query(&request.language, &request.video, number);
            client.send(format!("https://{}/api/v1/subtitles?{query}", client.host()), None)
        };
        let read = |response: Response| {
            if response.status == 200 { response.json::<Page>() } else { Err(response.problem()) }
        };
        let mut first = ask(self, 1);
        let mut pages = MAX_PAGES;
        if first.rejects_session() && self.state.token.is_some() {
            // Searches work without an account, and the next download logs in again.
            (self.state.token, self.state.host) = (None, None);
            first = ask(self, 1);
            pages -= 1;
        }
        let mut rows = read(first)?.data;
        for number in 2..=pages {
            // With a hash, `total_pages` is 1 even if there are more, but every page except the last is full.
            if rows.len() < PAGE * (number as usize - 1) {
                break;
            }
            // The first page is worth showing even if another one fails.
            let Ok(next) = read(ask(self, number)) else { break };
            rows.extend(next.data);
        }
        Ok(rows)
    }

    fn has_account(&self) -> bool {
        !self.settings.username.is_empty() && !self.settings.password.is_empty()
    }

    fn log_in(&mut self) -> Result<(), String> {
        #[derive(Deserialize)]
        struct Session {
            token: String,
            base_url: Option<String>,
        }
        let account = json!({"username": self.settings.username, "password": self.settings.password});
        let response = self.send(format!("https://{API}/api/v1/login"), Some(account));
        if response.status == 401 {
            return Err("OpenSubtitles rejected the user name or the password.".into());
        }
        if response.status != 200 {
            return Err(response.problem());
        }
        let session: Session = response.json()?;
        self.state.token = Some(session.token);
        self.state.host = session.base_url;
        Ok(())
    }

    fn download(&mut self, file: u64) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Download {
            link: String,
            remaining: Option<i64>,
            reset_time_utc: Option<String>,
        }
        let mut fresh = false;
        if self.has_account() && self.state.token.is_none() {
            self.log_in()?;
            fresh = true;
        }
        let ask = |client: &Self| {
            let body = json!({"file_id": file, "sub_format": "srt"});
            client.send(format!("https://{}/api/v1/download", client.host()), Some(body))
        };
        let mut response = ask(self);
        if response.rejects_session() && self.state.token.is_some() && !fresh {
            self.state.token = None;
            self.log_in()?;
            response = ask(self);
        }
        if response.status != 200 {
            return Err(response.problem());
        }
        let download: Download = response.json()?;
        if let Some(remaining) = download.remaining {
            self.state.quota = format!("{remaining} downloads left");
            if let Some(reset) = download.reset_time_utc.as_deref().and_then(|time| time.get(..16)) {
                self.state.quota += &format!(" until {} UTC", reset.replace('T', " "));
            }
            self.state.quota += ".";
        }
        // The link itself grants the download, so the key stays out of it.
        let file = (self.http)(json!({"url": download.link}));
        if file.status != 200 {
            return Err(file.problem());
        }
        Ok(file.body.trim_start_matches('\u{feff}').to_owned())
    }
}

/// Runs a request and returns its answer with the state and the message for Jelly.
fn respond<T: DeserializeOwned>(
    input: &[u8],
    http: &Http,
    run: impl FnOnce(&mut Client, T) -> Result<Value, String>,
) -> Vec<u8> {
    let input: Input<T> = serde_json::from_slice(input).expect("Jelly sends valid input");
    let state = serde_json::from_str(&input.state).unwrap_or_default();
    let mut client = Client { settings: &input.configuration, state, http };
    let result = if input.configuration.api_key.trim().is_empty() {
        Err("Add an API key to search. Create one at opensubtitles.com/consumers.".into())
    } else {
        run(&mut client, input.request)
    };
    let (mut output, message) = match result {
        Ok(output) => (output, client.state.quota.clone()),
        Err(problem) => (json!({}), problem),
    };
    output["message"] = json!(message);
    output["state"] = json!(serde_json::to_string(&client.state).expect("the state is plain text"));
    output.to_string().into_bytes()
}

/// Finds subtitles for a video.
pub fn search(input: &[u8], http: &Http) -> Vec<u8> {
    respond(input, http, |client, request: Search| Ok(json!({"subtitles": offers(client.find(&request)?)})))
}

/// Downloads one of them.
pub fn fetch(input: &[u8], http: &Http) -> Vec<u8> {
    respond(input, http, |client, request: Fetch| {
        let file = request.id.parse().map_err(|_| "This subtitle does not exist.")?;
        Ok(json!({"data": client.download(file)?}))
    })
}

#[cfg(target_arch = "wasm32")]
mod abi {
    use super::*;

    #[used]
    #[unsafe(link_section = "jelly")]
    static JELLY: [u8; include_bytes!("../plugin.json").len()] = *include_bytes!("../plugin.json");

    #[unsafe(no_mangle)]
    static jelly_abi_1: u8 = 1;

    #[link(wasm_import_module = "jelly")]
    unsafe extern "C" {
        #[link_name = "http"]
        safe fn jelly_http(request: *const u8, length: usize) -> u64;
    }

    /// Never frees, because Jelly drops the whole instance after one call.
    #[unsafe(no_mangle)]
    extern "C" fn alloc(length: usize) -> *mut u8 {
        Box::leak(vec![0; length].into_boxed_slice()).as_mut_ptr()
    }

    fn http(request: Value) -> Response {
        let request = request.to_string();
        let response = jelly_http(request.as_ptr(), request.len());
        // SAFETY: Jelly returns a buffer from `alloc` that it has filled.
        let response = unsafe { std::slice::from_raw_parts((response >> 32) as *const u8, response as u32 as usize) };
        serde_json::from_slice(response).expect("Jelly sends valid responses")
    }

    fn run(function: Function, input: *const u8, length: usize) -> u64 {
        // SAFETY: Jelly passes a buffer from `alloc` that it has filled.
        let input = unsafe { std::slice::from_raw_parts(input, length) };
        let output = Box::leak(function(input, &http).into_boxed_slice());
        (output.as_ptr() as u64) << 32 | output.len() as u64
    }

    #[unsafe(no_mangle)]
    extern "C" fn search(input: *const u8, length: usize) -> u64 {
        run(super::search, input, length)
    }

    #[unsafe(no_mangle)]
    extern "C" fn fetch(input: *const u8, length: usize) -> u64 {
        run(super::fetch, input, length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn find(short: &str, video: Value) -> String {
        let language = Language { code: "xyz".into(), short: short.into() };
        query(&language, &serde_json::from_value(video).unwrap(), 1)
    }

    #[test]
    fn searches_use_the_best_identifier() {
        let film = json!({"kind": "Movie", "title": "Día & Noche", "year": 1999, "imdb": "tt0133093", "tmdb": "603",
            "hash": "8E245D9679D31E12"});
        assert_eq!(find("fr", film), "imdb_id=133093&languages=fr&moviehash=8e245d9679d31e12");
        assert_eq!(find("pt", json!({"kind": "Movie", "tmdb": "603"})), "languages=pt-br,pt-pt&tmdb_id=603");
        let unknown = json!({"kind": "Movie", "title": "Día & Noche", "year": 1999, "imdb": "none"});
        assert_eq!(find("", unknown), "languages=xyz&query=d%c3%ada+%26+noche&type=movie&year=1999");
        let mut episode = json!({"kind": "Episode", "title": "Pilot", "season": 1, "episode": 2, "series": "Show",
            "imdb": "tt5", "series_imdb": "tt0903747"});
        let place = "episode_number=2&languages=en";
        assert_eq!(find("en", episode.clone()), format!("{place}&parent_imdb_id=903747&season_number=1"));
        episode["series_imdb"] = Value::Null;
        assert_eq!(find("en", episode.clone()), "imdb_id=5&languages=en");
        episode["imdb"] = Value::Null;
        assert_eq!(find("en", episode), format!("{place}&query=show&season_number=1&type=episode"));
    }

    /// Calls a function with scripted responses. Returns its output and the requests it made.
    fn talk(function: Function, input: Value, responses: &[(u16, Value)]) -> (Value, Vec<Value>) {
        let (log, left) = (RefCell::new(vec![]), RefCell::new(responses.iter()));
        let output = function(input.to_string().as_bytes(), &|request| {
            log.borrow_mut().push(request);
            let (status, body) = left.borrow_mut().next().expect("no more requests");
            let body = body.as_str().map_or_else(|| body.to_string(), str::to_owned);
            Response { status: *status, body }
        });
        assert!(left.borrow_mut().next().is_none(), "fewer requests than expected");
        (serde_json::from_slice(&output).unwrap(), log.into_inner())
    }

    fn input(user: &str, state: &str, rest: Value) -> Value {
        let mut input = json!({"configuration": {"ApiKey": "key", "Username": user, "Password": user}, "state": state});
        input.as_object_mut().unwrap().extend(rest.as_object().unwrap().clone());
        input
    }

    #[test]
    fn exact_matches_come_first_and_automatic_translations_last() {
        let row = |id: u64, changes: Value| {
            let mut row = json!({"language": "es", "release": "Cut", "files": [{"file_id": id, "file_name": "a.srt"}],
                "moviehash_match": false});
            row.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
            json!({"attributes": row})
        };
        let page = json!({"data": [
            row(1, json!({"ai_translated": true, "moviehash_match": true})),
            row(2, json!({"release": " ", "hearing_impaired": true, "language": "pt-BR"})),
            row(3, json!({"moviehash_match": true, "foreign_parts_only": true})),
            row(4, json!({"files": [{"file_id": 5, "file_name": "1"}, {"file_id": 6, "file_name": "2"}]})),
            row(7, json!({"moviehash_match": null, "release": null})),
        ]});
        let request = input("", "", json!({"language": {"code": "spa", "short": "es"}, "video": {"tmdb": "1"}}));
        let (output, _) = talk(search, request.clone(), &[(200, page)]);
        let names: Vec<_> = output["subtitles"].as_array().unwrap().iter().map(|row| row["name"].clone()).collect();
        assert_eq!(json!(names), json!(["Cut", "a.srt (pt-BR)", "a.srt", "Cut (automatic translation)"]));
        let first = json!({"id": "3", "name": "Cut", "forced": true, "hearing_impaired": false, "hash_match": true});
        assert_eq!(output["subtitles"][0], first);
        let (output, _) = talk(search, request, &[(401, json!({}))]);
        assert!(output["message"].as_str().unwrap().contains("API key") && output["subtitles"].is_null());
    }

    #[test]
    fn searches_read_every_page_from_the_server_of_the_account() {
        // `total_pages` is what the service says when a search has a hash.
        let page = |first: u64, rows: u64| {
            let row = |id| json!({"attributes": {"files": [{"file_id": id}], "moviehash_match": id == 160}});
            json!({"total_pages": 1, "data": (first..first + rows).map(row).collect::<Vec<_>>()})
        };
        let state = json!({"token": "abc", "host": "vip-api.opensubtitles.com", "quota": ""}).to_string();
        let video = json!({"tmdb": "1", "hash": "ab"});
        let request = input("me", &state, json!({"language": {"code": "spa", "short": "es"}, "video": video}));
        let ids = |output: &Value| {
            let rows = output["subtitles"].as_array().unwrap().iter();
            rows.map(|row| row["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        let pages = [(200, page(1, 50)), (200, page(51, 50)), (200, page(101, 50)), (200, page(151, 50))];
        let (output, log) = talk(search, request.clone(), &pages);
        assert_eq!((ids(&output).len(), &*ids(&output)[0]), (200, "160"));
        let start = "https://vip-api.opensubtitles.com/api/v1/subtitles?languages=ea,es&moviehash=ab";
        assert_eq!(log[0]["url"], format!("{start}&tmdb_id=1"));
        assert_eq!(log[3]["url"], format!("{start}&page=4&tmdb_id=1"));
        assert_eq!(log[3]["headers"]["Authorization"], "Bearer abc");
        let (output, _) = talk(search, request.clone(), &[(200, page(1, 50)), (429, json!({}))]);
        assert_eq!(ids(&output).len(), 50);
        let (output, _) = talk(search, request.clone(), &[(200, page(1, 50)), (200, page(51, 3))]);
        assert_eq!(ids(&output).len(), 53);
        // An expired session costs one of the four requests that Jelly allows.
        let pages = [(401, json!({})), (200, page(1, 50)), (200, page(51, 50)), (200, page(101, 50))];
        let (output, log) = talk(search, request, &pages);
        assert_eq!(ids(&output).len(), 150);
        assert!(log[1]["url"].as_str().unwrap().starts_with("https://api.opensubtitles.com/"));
        assert!(log[1]["headers"].get("Authorization").is_none());
        assert!(!output["state"].as_str().unwrap().contains("abc"));
    }

    #[test]
    fn downloads_report_the_quota_and_renew_the_session() {
        let link = json!({"link": "https://www.opensubtitles.com/download/x", "remaining": 4,
            "reset_time_utc": "2026-12-26T23:59:59.999Z"});
        let session = json!({"token": "new", "base_url": "vip-api.opensubtitles.com"});
        let text = json!("\u{feff}1\n");
        let id = json!({"id": "42"});

        let (output, log) = talk(fetch, input("", "", id.clone()), &[(200, link.clone()), (200, text.clone())]);
        assert_eq!(
            (&output["data"], &output["message"]),
            (&json!("1\n"), &json!("4 downloads left until 2026-12-26 23:59 UTC."))
        );
        assert_eq!(log[0]["body"], json!({"file_id": 42, "sub_format": "srt"}));
        assert!(log[0]["headers"].get("Authorization").is_none());
        assert_eq!(log[1], json!({"url": "https://www.opensubtitles.com/download/x"}));

        let answers = [(200, session.clone()), (200, link.clone()), (200, text.clone())];
        let (output, log) = talk(fetch, input("me", "", id.clone()), &answers);
        assert_eq!(log[1]["url"], "https://vip-api.opensubtitles.com/api/v1/download");
        assert_eq!(log[1]["headers"]["Authorization"], "Bearer new");
        let state = output["state"].as_str().unwrap().replace("new", "old");
        let invalid = json!({"message": "Invalid token"});
        for expired in [(401, json!({})), (406, invalid.clone()), (500, invalid)] {
            let answers = [expired, (200, session.clone()), (200, link.clone()), (200, text.clone())];
            let (output, log) = talk(fetch, input("me", &state, id.clone()), &answers);
            assert_eq!(log[0]["headers"]["Authorization"], "Bearer old");
            assert_eq!(output["data"], "1\n");
        }

        let (output, _) = talk(fetch, input("me", "", id.clone()), &[(401, json!({}))]);
        assert!(output["message"].as_str().unwrap().contains("password"));
        let refusal = json!({"message": "You have downloaded your allowed 5 subtitles"});
        let (output, _) = talk(fetch, input("me", &state, id), &[(406, refusal)]);
        assert!(output["message"].as_str().unwrap().contains("allowed 5") && output["data"].is_null());
    }

    #[test]
    fn nothing_is_sent_without_a_key() {
        let mut request = input("", "", json!({"id": "42"}));
        request["configuration"]["ApiKey"] = json!(" ");
        let (output, _) = talk(fetch, request, &[]);
        assert!(output["message"].as_str().unwrap().contains("Add an API key"));
    }
}
