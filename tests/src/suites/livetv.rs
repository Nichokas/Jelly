//! Live TV guide browsing and timers, against a real XMLTV file under media/.jelly/LiveTv.

use std::path::Path;

use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use crate::harness::media::{fixture, link, poster};
use crate::harness::*;
use crate::json;

const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

fn minutes(count: i64) -> SignedDuration {
    SignedDuration::from_mins(count)
}

fn zone(hours: i8) -> TimeZone {
    TimeZone::fixed(Offset::constant(hours))
}

pub fn iso(moment: Timestamp) -> String {
    moment.strftime("%Y-%m-%dT%H:%M:%S.0000000Z").to_string()
}

pub fn xmltv_time(moment: Timestamp) -> String {
    moment.strftime("%Y%m%d%H%M%S +0000").to_string()
}

fn genre_id(name: &str) -> String {
    let name = format!("jelly:Genre:{}", name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).simple().to_string()
}

/// One programme. `start` and `stop` are minutes from now, written in the zone `offset` hours east of UTC.
fn airing(now: Timestamp, channel: &str, start: i64, stop: Option<i64>, offset: i8, title: &str, body: &str) -> String {
    let time = |at| (now + minutes(at)).to_zoned_datetime(zone(offset)).strftime("%Y%m%d%H%M%S %z").to_string();
    let stop = stop.map(|at| format!(" stop=\"{}\"", time(at))).unwrap_or_default();
    format!(
        "<programme start=\"{}\"{stop} channel=\"{channel}.example\"><title lang=\"en\">{title}</title>{body}</programme>",
        time(start)
    )
}

fn guide(now: Timestamp, extra: &str) -> String {
    let add = |channel, start, stop, title, body| airing(now, channel, start, Some(stop), 0, title, body);
    let programmes = [
        add("news", -180, -120, "Morning News", "<category>News</category>"),
        airing(
            now,
            "news",
            -30,
            Some(30),
            1,
            "Night Shift",
            "<sub-title>Double Back</sub-title><desc>A long night &amp; a short fuse.</desc>\
             <category>Drama</category><episode-num system=\"xmltv_ns\">0.1.</episode-num>",
        ),
        airing(
            now,
            "news",
            30,
            Some(90),
            -5,
            "Night Shift",
            "<category>Drama</category><episode-num system=\"onscreen\">S01E03</episode-num>\
             <previously-shown/><rating system=\"MPAA\"><value>TV-14</value></rating>",
        ),
        airing(now, "news", 90, None, 0, "Late News", "<category>News</category>"),
        add("news", 150, 165, "Weather", "<category>Weather</category>"),
        add("kids", -10, 50, "Cartoon Hour", "<category>Kids</category><icon src=\"http://192.0.2.1/cartoon.png\"/>"),
        add("kids", 120, 240, "Football Live", "<category>Sports</category><live/>"),
        add("movies", -60, 60, "Big Film", "<category>Movie</category><category>Drama</category><date>1999</date>"),
        add("movies", 60, 180, "Second Feature", "<category>Movie</category>"),
        add("movies", -72 * 60, -71 * 60, "Stale Broadcast", ""),
        add("ghost", 0, 60, "Unlisted Channel Show", ""),
    ];
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE tv SYSTEM "xmltv.dtd">
<tv generator-info-name="check_livetv">
  <channel id="news.example"><display-name>News One</display-name><display-name>101</display-name>
    <icon src="http://192.0.2.1/news.png"/></channel>
  <channel id="kids.example"><display-name>Kids Two</display-name><lcn>7</lcn></channel>
  <channel id="movies.example"><display-name>202</display-name><display-name>Movie Max</display-name></channel>
  {extra}
  {}
</tv>
"#,
        programmes.concat()
    )
}

pub fn names(result: &Json) -> Vec<&str> {
    result.items().iter().map(|item| item["Name"].str()).collect()
}

fn sorted(result: &Json) -> Vec<&str> {
    let mut names = names(result);
    names.sort();
    names
}

/// Jellyfin 12.4 returns JSON null here, although its OpenAPI schema requires an object.
pub fn missing_timer(client: &Client, id: &str) {
    let response = client.request("GET", format!("/LiveTv/Timers/{id}")).send().unwrap();
    assert!(response.status == 200 && response.body == b"null", "{}", response.preview());
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    for show in ["Night Shift", "Quiet Show"] {
        link(&movie, media.join(format!("{show}/Season 01/{show} - S01E01.mp4")));
    }
    poster(media.join("Night Shift/poster.jpg"));
    let path = mkdir(media.join(".jelly/LiveTv")).join("guide.xml");
    let password = secret();
    let now = Timestamp::from_second(Timestamp::now().as_second() / 60 * 60).unwrap();
    browse(directory, &password, &path, now);
    timers(directory, &password, &path, now);
}

fn browse(directory: &Path, password: &str, path: &Path, now: Timestamp) {
    let server = Launch::new(directory, password).start();
    for route in ["/LiveTv/Programs", "/LiveTv/Channels"] {
        server.anonymous().call("GET", route, 401);
    }
    let client = server.login("viewer", password);
    let get = |route: &str| client.get(route);
    let refuse = |route: &str, status| client.call("GET", route, status);
    assert!(!get("/Users/Me")["Policy"]["EnableLiveTvManagement"].truthy());

    // Without a guide file nothing is listed and nothing is invented.
    for route in ["/LiveTv/Channels", "/LiveTv/Programs", "/LiveTv/Programs/Recommended"] {
        assert_eq!(get(route), json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}), "{route}");
    }
    let empty = get("/LiveTv/GuideInfo");
    assert_eq!(empty["StartDate"], empty["EndDate"]);

    write(path, guide(now, ""));
    let channels = get("/LiveTv/Channels");
    assert_eq!(names(&channels), ["Kids Two", "News One", "Movie Max"]);
    assert_eq!(Json::from(channels["Items"].col("Number")), ["7", "101", "202"]);
    assert!(channels.items().iter().all(|c| c["Type"] == "TvChannel" && c["ChannelType"] == "TV"));
    assert!(channels.items().iter().all(|c| !c.has("MediaSources")));
    let current: Vec<_> = channels.items().iter().map(|c| c["CurrentProgram"]["Name"].str()).collect();
    assert_eq!(current, ["Cartoon Hour", "Night Shift", "Big Film"]);
    let plain = get("/LiveTv/Channels?addCurrentProgram=false");
    assert!(plain.items().iter().all(|c| !c.has("CurrentProgram")));
    let id = |name: &str| channels["Items"].find("Name", name)["Id"].str();
    let (news, kids, max) = (id("News One"), id("Kids Two"), id("Movie Max"));
    let page = get("/LiveTv/Channels?startIndex=1&limit=1");
    assert_eq!(names(&page), ["News One"]);
    assert!(page["TotalRecordCount"] == 3 && page["StartIndex"] == 1);
    for (query, expected) in [
        ("sortBy=SortName", &["Kids Two", "Movie Max", "News One"][..]),
        ("sortBy=Name&sortOrder=Descending", &["News One", "Movie Max", "Kids Two"]),
        ("isMovie=true", &["Movie Max"]),
        ("isSports=true", &["Kids Two"]),
    ] {
        assert_eq!(names(&get(&format!("/LiveTv/Channels?{query}"))), expected, "{query}");
    }
    for query in ["type=Radio", "isFavorite=true", "isLiked=true"] {
        assert_eq!(get(&format!("/LiveTv/Channels?{query}"))["TotalRecordCount"], 0, "{query}");
    }
    assert_eq!(get("/LiveTv/Channels?type=TV")["TotalRecordCount"], 3);
    // An optional enum reads an unknown name as no filter in Jellyfin 12.4.
    assert_eq!(get("/LiveTv/Channels?type=Satellite")["TotalRecordCount"], 3);
    let detail = get(&format!("/LiveTv/Channels/{max}"));
    assert!(detail["Name"] == "Movie Max" && detail["CurrentProgram"]["Name"] == "Big Film");
    refuse(&format!("/LiveTv/Channels/{}", random_id()), 404);
    // Jellyfin 12.4's GUID model binding rejects a malformed channel id.
    refuse("/LiveTv/Channels/not-an-id", 400);

    let everything = get("/LiveTv/Programs");
    // The stale airing and the programme on an undeclared channel are dropped.
    assert_eq!(everything["TotalRecordCount"], 9, "{:?}", names(&everything));
    assert!(everything.items().is_sorted_by_key(|item| item["StartDate"].str()));
    assert!(!names(&everything).contains(&"Stale Broadcast"));
    assert!(!names(&everything).contains(&"Unlisted Channel Show"));
    let named = |name: &str| everything.items().iter().filter(|item| item["Name"] == name).collect::<Vec<_>>();
    let [first, second] = named("Night Shift")[..] else { panic!("Night Shift airs twice") };
    let window = |start, stop| [iso(now + minutes(start)), iso(now + minutes(stop))];
    assert_eq!([&first["StartDate"], &first["EndDate"]].map(Json::str), window(-30, 30));
    assert_eq!([&second["StartDate"], &second["EndDate"]].map(Json::str), window(30, 90));
    assert!(first["ParentIndexNumber"] == 1 && first["IndexNumber"] == 2 && first["EpisodeTitle"] == "Double Back");
    assert!(second["ParentIndexNumber"] == 1 && second["IndexNumber"] == 3);
    assert!(second["IsRepeat"].truthy() && !first["IsRepeat"].truthy() && second["OfficialRating"] == "TV-14");
    assert!(first["IsSeries"].truthy() && first["ChannelId"] == news && !first.has("Overview"));
    assert_eq!(named("Late News")[0]["EndDate"], named("Weather")[0]["StartDate"]);
    let film = named("Big Film")[0];
    assert!(film["IsMovie"].truthy() && !film["IsSeries"].truthy() && film["ProductionYear"] == 1999);
    assert_eq!(film["GenreItems"], ["Movie", "Drama"].map(|name| json!({"Name": name, "Id": genre_id(name)})));
    let football = named("Football Live")[0];
    assert!(football["IsLive"].truthy() && football["IsSports"].truthy());
    assert!(everything.items().iter().all(|item| item["ImageTags"] == json!({})));
    let overview = get(&format!("/LiveTv/Programs?fields=Overview&channelIds={news}&isAiring=true"));
    assert_eq!(overview["Items"][0]["Overview"], "A long night & a short fuse.");

    let programs = |query: &str| get(&format!("/LiveTv/Programs?{query}"));
    assert_eq!(programs(&format!("channelIds={news}")).items().len(), 5);
    let both = programs(&format!("channelIds={news}&channelIds={kids}"));
    assert_eq!(sorted(&programs(&format!("channelIds={news},{kids}"))), sorted(&both));
    assert_eq!(both.items().len(), 7);
    assert_eq!(programs("hasAired=false").items().len(), 8);
    let entertainment = ["Big Film", "Cartoon Hour", "Second Feature"];
    let overlap =
        format!("minEndDate={}&maxStartDate={}", quote(&iso(now + minutes(60))), quote(&iso(now + minutes(120))));
    for (query, expected) in [
        ("isAiring=true", &["Big Film", "Cartoon Hour", "Night Shift"][..]),
        ("isMovie=true&isKids=true", &entertainment),
        ("genres=Drama|sports", &["Big Film", "Football Live", "Night Shift", "Night Shift"]),
        (&format!("genreIds={}", genre_id("Drama")), &["Big Film", "Night Shift", "Night Shift"]),
        // The guide grid asks for programs that overlap a window.
        (&overlap, &["Big Film", "Football Live", "Late News", "Night Shift", "Second Feature"]),
    ] {
        assert_eq!(sorted(&programs(query)), expected, "{query}");
    }
    let offset = (now + minutes(120)).to_zoned_datetime(zone(2)).strftime("%Y-%m-%dT%H:%M:%S%:z").to_string();
    for (query, expected) in [
        ("hasAired=true", &["Morning News"][..]),
        ("isMovie=true", &["Big Film", "Second Feature"]),
        ("isKids=true", &["Cartoon Hour"]),
        ("isSeries=true", &["Night Shift", "Night Shift"]),
        ("isNews=true&hasAired=false", &["Late News"]),
        ("isMovie=false&isSeries=false&isNews=false&isKids=false&isSports=false", &["Weather"]),
        (&format!("minStartDate={}", iso(now + minutes(150))), &["Weather"]),
        (
            &format!("maxEndDate={}&hasAired=false", quote(&offset)),
            &["Big Film", "Night Shift", "Cartoon Hour", "Night Shift"],
        ),
        ("sortBy=Name&sortOrder=Descending&limit=2", &["Weather", "Second Feature"]),
    ] {
        assert_eq!(names(&programs(query)), expected, "{query}");
    }
    let search = |body: Json| client.post("/LiveTv/Programs", body, 200).json();
    assert_eq!(sorted(&get("/LiveTv/Channels?isMovie=true&isKids=true")), ["Kids Two", "Movie Max"]);
    assert_eq!(sorted(&get("/LiveTv/Programs/Recommended?isMovie=true&isKids=true")), entertainment);
    assert_eq!(sorted(&search(json!({"IsMovie": true, "IsKids": true}))), entertainment);
    let paged = programs("sortBy=StartDate&startIndex=7&limit=5");
    assert!(paged["TotalRecordCount"] == 9 && paged["Items"].len() == 2);
    assert_eq!(programs("seriesTimerId=abc")["TotalRecordCount"], 0);
    let user = get("/Users/Me")["Id"].clone();
    assert_eq!(programs(&format!("userId={}", user.str())).items().len(), 9);
    let (unknown, first_id) = (random_id(), first["Id"].str());
    let (channel, program) = (format!("Channels/{max}"), format!("Programs/{first_id}"));
    for route in ["Channels", "Programs", "Programs/Recommended", "Recordings", &channel, &program] {
        refuse(&format!("/LiveTv/{route}?userId={unknown}"), 403);
        refuse(&format!("/LiveTv/{route}?userId=invalid"), 400);
    }
    for query in ["isMovie=maybe", "minStartDate=yesterday", "startIndex=x", "librarySeriesId=nope"] {
        refuse(&format!("/LiveTv/Programs?{query}"), 400);
    }

    // Jellyfin Web asks for upcoming airings of the series on its detail page.
    let series = get("/Items?includeItemTypes=Series&recursive=true");
    assert_eq!(sorted(&series), ["Night Shift", "Quiet Show"]);
    let of_series = |id: &str, more: &str| programs(&format!("librarySeriesId={id}{more}"));
    let airings = of_series(series["Items"].find("Name", "Night Shift")["Id"].str(), "&hasAired=false");
    assert!(names(&airings) == ["Night Shift", "Night Shift"] && airings["TotalRecordCount"] == 2);
    let film_id = get("/Items?includeItemTypes=Movie")["Items"][0]["Id"].clone();
    for id in [series["Items"].find("Name", "Quiet Show")["Id"].str(), &random_id(), film_id.str()] {
        assert_eq!(of_series(id, "")["TotalRecordCount"], 0);
    }

    let posted = search(json!({"ChannelIds": [max], "IsMovie": true, "Limit": 1, "SortBy": ["StartDate"],
        "SortOrder": ["Descending"], "EnableTotalRecordCount": true, "UserId": null}));
    assert!(names(&posted) == ["Second Feature"] && posted["TotalRecordCount"] == 2);
    let body = json!({"MinEndDate": iso(now + minutes(60)), "MaxStartDate": iso(now + minutes(120))});
    assert_eq!(sorted(&search(body)), sorted(&programs(&overlap)));
    client.post("/LiveTv/Programs", json!({"IsMovie": "perhaps"}), 400);
    client.post("/LiveTv/Programs", json!({"ChannelIds": [{"x": 1}]}), 400);

    let program = format!("/LiveTv/Programs/{first_id}");
    let detail = get(&program);
    assert!(detail["Name"] == "Night Shift" && detail["Overview"] == "A long night & a short fuse.");
    assert!(detail["ChannelName"] == "News One" && detail["Type"] == "Program");
    refuse(&format!("/LiveTv/Programs/{}", random_id()), 404);
    // Jellyfin Web opens a program or channel details page through the item routes.
    assert_eq!(get(&format!("/Items/{first_id}")), detail);
    assert_eq!(get(&format!("/Items/{max}"))["Name"], "Movie Max");

    let recommended = get("/LiveTv/Programs/Recommended");
    assert!(!names(&recommended).contains(&"Morning News") && recommended["TotalRecordCount"] == 8);
    assert_eq!(names(&recommended)[..3], ["Big Film", "Night Shift", "Cartoon Hour"]);
    let upcoming = get("/LiveTv/Programs/Recommended?isAiring=false&limit=2");
    assert_eq!(names(&upcoming), ["Night Shift", "Second Feature"]);
    // A series the user watches ranks ahead of everything else.
    let episodes = get("/Items?includeItemTypes=Episode&recursive=true");
    let episode = episodes["Items"].find("SeriesName", "Night Shift")["Id"].str();
    client.post(format!("/UserItems/{episode}/UserData"), json!({"Played": true}), 200);
    let recommended = get("/LiveTv/Programs/Recommended");
    assert_eq!(names(&recommended)[..3], ["Night Shift", "Night Shift", "Big Film"]);
    assert_eq!(names(&get("/LiveTv/Programs/Recommended?isMovie=true")), ["Big Film", "Second Feature"]);

    let info = get("/LiveTv/GuideInfo");
    assert_eq!(info["EndDate"], iso(now + minutes(240)));
    assert!(parse_time(info["StartDate"].str()) <= now + minutes(60));

    // Edits apply on the next request, without a library refresh.
    let docs = "<channel id=\"docs.example\"><display-name>Docs Four</display-name>\
                <display-name>404</display-name></channel>";
    write(path, guide(now, docs));
    assert_eq!(names(&get("/LiveTv/Channels")), ["Kids Two", "News One", "Movie Max", "Docs Four"]);
    assert_eq!(get(&program)["Id"], first_id);

    // Unsafe or unreadable guides list nothing.
    let laughs = "<?xml version=\"1.0\"?><!DOCTYPE tv [<!ENTITY a \"aaaaaaaaaa\">\
                  <!ENTITY b \"&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;\">]>\
                  <tv><channel id=\"x\"><display-name>&b;</display-name></channel></tv>";
    let outside = directory.join("outside.xml");
    let good = guide(now, "");
    write(&outside, &good);
    let utf16: Vec<u8> = [0xFEFF].into_iter().chain(good.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    let oversized = || {
        let file = std::fs::File::create(path).unwrap();
        file.set_len(33 * 1024 * 1024).unwrap();
    };
    let cases: [(&str, &dyn Fn()); 7] = [
        ("malformed", &|| write(path, &good[..good.len() - 20])),
        ("internal DTD", &|| write(path, laughs)),
        ("wrong root", &|| write(path, "<rss><channel id=\"x\"/></rss>")),
        ("not UTF-8", &|| write(path, &utf16)),
        ("oversized", &oversized),
        ("symlink", &|| symlink(&outside, path)),
        ("absent", &|| ()),
    ];
    for (label, prepare) in cases {
        prepare();
        assert_eq!(get("/LiveTv/Channels")["TotalRecordCount"], 0, "{label}");
        assert_eq!(get("/LiveTv/Programs")["TotalRecordCount"], 0, "{label}");
        refuse(&program, 404);
        if label != "absent" {
            remove(path);
        }
        write(path, &good);
        assert_eq!(get("/LiveTv/Channels")["TotalRecordCount"], 3, "{label}");
        remove(path);
    }
}

fn timers(directory: &Path, password: &str, path: &Path, now: Timestamp) {
    // Later airings of Night Shift: one in the same time slot that the library already has,
    // one in another slot, and one on another channel in the same slot.
    let (owned_at, other_slot_at, other_channel_at) = (24 * 60 + 30, 51 * 60, 48 * 60 + 30);
    let later = [
        ("news", owned_at, "<episode-num system=\"xmltv_ns\">0.0.</episode-num>"),
        ("news", other_slot_at, ""),
        ("kids", other_channel_at, ""),
    ]
    .map(|(channel, start, number)| {
        let body = format!("<category>Drama</category>{number}");
        airing(now, channel, start, Some(start + 30), 0, "Night Shift", &body)
    });
    write(path, guide(now, &later.concat()));
    let launch = Launch::new(directory, password);

    {
        let server = launch.start();
        let client = server.login("viewer", password);
        let programs = client.get("/LiveTv/Programs");
        let feature = programs["Items"].find("Name", "Second Feature")["Id"].str();
        // Anyone may read timers. Only administrators may change them.
        assert_eq!(client.get("/LiveTv/Timers"), json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}));
        assert_eq!(client.get("/LiveTv/SeriesTimers")["TotalRecordCount"], 0);
        let defaults = client.get(format!("/LiveTv/Timers/Defaults?programId={feature}"));
        assert_eq!(defaults["Name"], "Second Feature");
        for kind in ["Timers", "SeriesTimers"] {
            let (list, one) = (format!("/LiveTv/{kind}"), format!("/LiveTv/{kind}/{}", random_id()));
            client.post(&list, json!({"ProgramId": feature}), 403);
            client.post(&one, json!({"ProgramId": feature}), 403);
            client.call("DELETE", &one, 403);
        }
        assert_eq!(client.get("/LiveTv/Timers")["TotalRecordCount"], 0);
    }

    let series_timer = manage(directory, &launch.clone().admin(), password, path, now);

    // Timers survive a restart. Cancelling a series timer removes its airings only.
    let server = launch.admin().start();
    let client = server.login("viewer", password);
    let timers = || client.get("/LiveTv/Timers");
    assert_eq!(names(&timers()), ["Night Shift", "Second Feature", "Late News", "Night Shift", "Night Shift"]);
    let route = format!("/LiveTv/SeriesTimers/{series_timer}");
    client.call("DELETE", &route, 204);
    client.call("GET", &route, 404);
    let after = timers();
    assert_eq!(names(&after), ["Second Feature", "Late News", "Night Shift"]);
    assert!(after.items().iter().all(|t| t.get("SeriesTimerId").is_none_or(|id| *id != series_timer)));
    assert_eq!(client.get(format!("/LiveTv/Programs?seriesTimerId={series_timer}"))["TotalRecordCount"], 0);
    // Without a guide, single timers stay listed and series airings that have not started go.
    remove(path);
    assert_eq!(names(&timers()), ["Second Feature", "Night Shift"]);
    assert_eq!(client.get("/LiveTv/SeriesTimers")["TotalRecordCount"], 1);
}

/// Everything an administrator does with timers. Returns the id of the series timer it leaves behind.
fn manage(directory: &Path, launch: &Launch, password: &str, path: &Path, now: Timestamp) -> String {
    let server = launch.start();
    let client = server.login("viewer", password);
    let get = |route: &str| client.get(route);
    let refuse = |route: &str, status| client.call("GET", route, status);
    let post = |route: &str, body: Json| client.post(route, body, 204);
    let reject = |route: &str, body: Json| client.post(route, body, 400);
    let delete = |route: &str, status| client.call("DELETE", route, status);

    // Administrators manage Live TV whatever EnableLiveTvManagement reports, as in Jellyfin.
    assert!(get("/Users/Me")["Policy"]["IsAdministrator"].truthy());
    // Without Live TV access a guide program is not an item either.
    let viewer = client.post("/Users/New", json!({"Name": "nolive", "Password": password}), 200).json()["Id"].clone();
    let viewer = viewer.str();
    let policy = get(&format!("/Users/{viewer}"))["Policy"].with("EnableLiveTvAccess", false);
    post(&format!("/Users/{viewer}/Policy"), policy);
    let nolive = server.login("nolive", password);
    let program = get("/LiveTv/Programs?limit=1")["Items"][0]["Id"].clone();
    nolive.call("GET", format!("/Items/{}", program.str()), 404);
    // Nor does it open a channel whose ID it learned elsewhere.
    let channel = get("/LiveTv/Channels?limit=1")["Items"][0]["Id"].clone();
    nolive.post("/LiveStreams/Open", json!({"ItemId": channel}), 403);

    let listed = |route: &str| {
        let result = get(route);
        assert!(result["TotalRecordCount"] == result["Items"].len() && result["StartIndex"] == 0);
        result
    };
    let timers = || listed("/LiveTv/Timers");
    let program = |matches: &dyn Fn(&Json) -> bool| {
        let programs = get("/LiveTv/Programs");
        programs.items().iter().find(|program| matches(program)).expect("the guide has the program").clone()
    };
    let named = |name: &str| program(&|p| p["Name"] == name);
    let shift_at = |start| program(&|p| p["Name"] == "Night Shift" && p["StartDate"] == iso(now + minutes(start)));

    let channels = get("/LiveTv/Channels");
    let channel = |name: &str| channels["Items"].find("Name", name)["Id"].str();
    let (news, kids, max) = (channel("News One"), channel("Kids Two"), channel("Movie Max"));
    let (feature, film) = (named("Second Feature"), named("Big Film"));
    let (repeat, owned, other_slot) = (shift_at(30), shift_at(24 * 60 + 30), shift_at(51 * 60));
    let other_channel = program(&|p| p["Name"] == "Night Shift" && p["ChannelName"] == "Kids Two");
    let (feature_id, film_id, repeat_id) = (feature["Id"].str(), film["Id"].str(), repeat["Id"].str());
    let (owned_id, other_slot_id, other_channel_id) =
        (owned["Id"].str(), other_slot["Id"].str(), other_channel["Id"].str());

    // Jellyfin treats a missing user as an unpersonalized guide for admins.
    let unknown = Uuid::new_v4().to_string();
    for route in ["Channels", "Programs", &format!("Channels/{max}"), &format!("Programs/{film_id}")] {
        assert_eq!(get(&format!("/LiveTv/{route}?userId={unknown}")), get(&format!("/LiveTv/{route}")));
    }
    for route in ["Channels", "Programs"] {
        refuse(&format!("/LiveTv/{route}/{}?userId={unknown}", random_id()), 404);
    }
    let unpersonalized = client.post("/LiveTv/Programs", json!({"UserId": unknown}), 200).json();
    assert_eq!(unpersonalized, get("/LiveTv/Programs"));
    let recommended = "/LiveTv/Programs/Recommended";
    assert_eq!(get(recommended)["Items"][0]["Name"], "Night Shift");
    assert_eq!(get(&format!("{recommended}?userId={unknown}"))["Items"][0]["Name"], "Big Film");
    let sample = link(&directory.join("media/A film.mp4"), path.with_file_name("Recordings").join("Sample.mp4"));
    let recordings = get(&format!("/LiveTv/Recordings?userId={unknown}"));
    let recording = recordings["Items"].only();
    assert!(recording["Name"] == "Sample" && !recording["CanDelete"].truthy());
    remove(sample);
    for route in ["Channels", "Programs", "Programs/Recommended", "Recordings"] {
        get(&format!("/LiveTv/{route}?userId={viewer}"));
        nolive.call("GET", format!("/LiveTv/{route}?userId={unknown}"), 403);
    }
    // Recommendations follow the history of the account an administrator names.
    assert_eq!(get(&format!("{recommended}?userId={viewer}"))["Items"][0]["Name"], "Big Film");

    // Defaults start from the program. A repeat does not default to new airings only.
    let defaults_for = |id: &str| get(&format!("/LiveTv/Timers/Defaults?programId={id}"));
    let defaults = defaults_for(repeat_id);
    let expected = json!({"Name": "Night Shift", "ChannelId": news, "ProgramId": repeat_id,
        "StartDate": repeat["StartDate"], "EndDate": repeat["EndDate"], "Days": DAYS, "DayPattern": "Daily",
        "PrePaddingSeconds": 0, "PostPaddingSeconds": 0, "KeepUntil": "UntilDeleted", "KeepUpTo": 0,
        "Type": "SeriesTimer", "Id": "eb075d6a62e2edc6b764a304633d33c0", "ServiceName": "Emby"});
    let keys: Vec<_> = expected.obj().keys().map(String::as_str).collect();
    assert_eq!(defaults.pick(&keys), expected);
    assert!(defaults["RecordAnyTime"].truthy() && !defaults["RecordAnyChannel"].truthy());
    assert!(!defaults["RecordNewOnly"].truthy() && !defaults["SkipEpisodesInLibrary"].truthy());
    assert_eq!(get("/LiveTv/Info")["Services"][0]["Name"], "Emby");
    let shows = get("/Items?includeItemTypes=Series&recursive=true");
    let show = get(&format!("/Items/{}", shows["Items"].find("Name", "Night Shift")["Id"].str()));
    assert_eq!(defaults["ParentPrimaryImageItemId"], show["Id"]);
    assert_eq!(defaults["ParentPrimaryImageTag"], show["ImageTags"]["Primary"]);
    let feature_defaults = defaults_for(feature_id);
    assert!(feature_defaults["RecordNewOnly"].truthy() && !feature_defaults.has("ParentPrimaryImageTag"));
    let plain = get("/LiveTv/Timers/Defaults");
    assert_eq!(plain["ParentPrimaryImageItemId"], show["Id"]);
    assert_eq!(plain["ParentPrimaryImageTag"], show["ImageTags"]["Primary"]);
    assert!(!plain.has("Name") && !plain.has("ProgramId") && plain["RecordNewOnly"].truthy());
    assert_eq!(defaults_for(&random_id()), plain);

    // A single timer copies the guide program and reports that it has not recorded yet.
    post("/LiveTv/Timers", json!({"ProgramId": feature_id, "PrePaddingSeconds": 60}));
    let created = timers();
    let timer = created["Items"].only();
    let timer_id = timer["Id"].str();
    let expected = json!({"ProgramId": feature_id, "ChannelId": max, "ChannelName": "Movie Max",
        "Name": "Second Feature", "StartDate": feature["StartDate"], "EndDate": feature["EndDate"], "Status": "New",
        "Type": "Timer", "PrePaddingSeconds": 60});
    let keys: Vec<_> = expected.obj().keys().map(String::as_str).collect();
    assert_eq!(timer.pick(&keys), expected);
    assert!(!timer.has("SeriesTimerId"));
    assert!(timer["ProgramInfo"]["Id"] == feature_id && timer["ProgramInfo"]["TimerId"] == timer_id);
    let timer_route = format!("/LiveTv/Timers/{timer_id}");
    assert_eq!(get(&timer_route), timer);
    assert_eq!(get(&format!("/LiveTv/Programs/{feature_id}"))["TimerId"], timer_id);
    assert_eq!(named("Second Feature")["TimerId"], timer_id);
    assert!(!named("Big Film").has("TimerId"));
    let current = get(&format!("/LiveTv/Channels/{max}"))["CurrentProgram"].clone();
    assert!(current.get("TimerId").is_none_or(Json::is_null));
    // A program records once, and a program that has ended or is unknown is refused.
    for id in [feature_id, named("Morning News")["Id"].str(), &random_id()] {
        reject("/LiveTv/Timers", json!({"ProgramId": id}));
    }
    // A program on the air records from now, as in Jellyfin. With no tuner for its
    // channel, the recording fails at once.
    post("/LiveTv/Timers", json!({"ProgramId": film_id}));
    let failed = timers()["Items"].find("Name", "Big Film").clone();
    assert_eq!(failed["Status"], "Error");
    assert!(!get(&format!("/LiveTv/Programs/{film_id}")).has("TimerId"));
    delete(&format!("/LiveTv/Timers/{}", failed["Id"].str()), 204);

    // A manual timer needs a known channel and a sensible window.
    let start = now + minutes(600);
    let manual = json!({"ChannelId": kids, "StartDate": iso(start), "EndDate": iso(start + minutes(60)),
        "Name": "Manual block", "KeepUntil": "UntilWatched"});
    post("/LiveTv/Timers", manual.clone());
    for change in [
        json!({"ChannelId": random_id()}),
        json!({"ChannelId": "nope"}),
        json!({"EndDate": iso(start)}),
        json!({"EndDate": iso(start + minutes(25 * 60))}),
        json!({"StartDate": iso(now - minutes(180)), "EndDate": iso(now - minutes(120))}),
        json!({"StartDate": null}),
        json!({"KeepUntil": "Forever"}),
        json!({"PrePaddingSeconds": -5}),
        json!({"Priority": "high"}),
    ] {
        reject("/LiveTv/Timers", manual.merged(change));
    }
    reject("/LiveTv/Timers", json!([manual]));
    let all = timers();
    let block = all["Items"].find("Name", "Manual block");
    assert!(!block.has("ProgramId") && !block.has("ProgramInfo") && block["KeepUntil"] == "UntilWatched");
    assert_eq!(names(&all), ["Second Feature", "Manual block"]);
    assert_eq!(names(&listed(&format!("/LiveTv/Timers?channelId={kids}"))), ["Manual block"]);
    assert!(listed("/LiveTv/Timers?isActive=true").items().is_empty());
    assert_eq!(listed("/LiveTv/Timers?isScheduled=true").items().len(), 2);
    refuse("/LiveTv/Timers?isScheduled=maybe", 400);
    refuse("/LiveTv/Timers?channelId=nope", 400);

    // Updates change recording settings. A timer that becomes due fires at once and, with
    // no tuner for its channel, reports an error.
    post(&timer_route, json!({"PostPaddingSeconds": 30, "IsPostPaddingRequired": true}));
    let updated = get(&timer_route);
    assert!(updated["PrePaddingSeconds"] == 60 && updated["PostPaddingSeconds"] == 30);
    assert!(updated["IsPostPaddingRequired"] == true && updated["StartDate"] == timer["StartDate"]);
    post(&timer_route, json!({"PrePaddingSeconds": 2 * 3600}));
    assert_eq!(get(&timer_route)["Status"], "Error");
    assert_eq!(names(&listed("/LiveTv/Timers?isScheduled=false")), ["Second Feature"]);
    reject(&timer_route, json!({"PrePaddingSeconds": 86401}));
    client.post(format!("/LiveTv/Timers/{}", random_id()), json!({"Priority": 1}), 404);
    let block_id = block["Id"].str();
    delete(&format!("/LiveTv/Timers/{block_id}"), 204);
    missing_timer(&client, block_id);
    delete(&format!("/LiveTv/Timers/{block_id}"), 404);
    delete("/LiveTv/Timers/not-an-id", 404);

    // A series timer saved from the defaults records every upcoming airing on its channel.
    post("/LiveTv/SeriesTimers", defaults);
    let created = listed("/LiveTv/SeriesTimers");
    let series = created["Items"].only();
    let sid = series["Id"].str();
    assert!(series["Name"] == "Night Shift" && series["ChannelId"] == news);
    assert!(series["ProgramId"] == repeat_id && series["Days"] == DAYS);
    let series_route = format!("/LiveTv/SeriesTimers/{sid}");
    assert_eq!(get(&series_route), series);
    refuse(&format!("/LiveTv/SeriesTimers/{}", random_id()), 404);

    let recorded = || {
        let all = timers();
        let of_series = |t: &&Json| t.get("SeriesTimerId").is_some_and(|id| *id == sid);
        let found = Json::from(all.items().iter().filter(of_series).cloned().collect::<Vec<_>>());
        assert_eq!(found, listed(&format!("/LiveTv/Timers?seriesTimerId={sid}"))["Items"]);
        assert!(found.iter().all(|t| t["Status"] == "New" && t["Name"] == "Night Shift"));
        Json::from(found.col("ProgramId"))
    };
    assert_eq!(recorded(), [repeat_id, owned_id, other_slot_id]);
    assert_eq!(get(&format!("/LiveTv/Programs/{repeat_id}"))["SeriesTimerId"], sid);
    assert_eq!(get(&format!("/LiveTv/Programs?seriesTimerId={sid}"))["Items"].len(), 5);
    assert_eq!(get(&format!("/LiveTv/Programs?seriesTimerId={}", random_id()))["TotalRecordCount"], 0);
    assert!(listed(&format!("/LiveTv/Timers?seriesTimerId={}", random_id())).items().is_empty());

    let update = |body: Json| post(&series_route, body);
    update(json!({"RecordAnyChannel": true, "RecordAnyTime": false, "Priority": 9}));
    assert_eq!(recorded(), [repeat_id, owned_id, other_channel_id]);
    update(json!({"RecordNewOnly": true, "SkipEpisodesInLibrary": true}));
    assert_eq!(recorded(), [other_channel_id]);
    update(json!({"Days": []}));
    assert!(recorded().arr().is_empty());
    let saved = get(&series_route);
    assert!(saved["Days"].arr().is_empty() && !saved.has("DayPattern"));
    update(json!({"DayPattern": "Daily", "RecordNewOnly": false, "SkipEpisodesInLibrary": false}));
    assert_eq!(recorded(), [repeat_id, owned_id, other_channel_id]);
    let saved = get(&series_route);
    assert!(saved["Priority"] == 9 && saved["RecordAnyChannel"] == true && saved["RecordAnyTime"] == false);
    update(saved.clone());
    assert_eq!(get(&series_route), saved);
    for change in [
        json!({"Days": ["Funday"]}),
        json!({"KeepUpTo": -1}),
        json!({"ChannelId": random_id()}),
        json!({"ProgramId": random_id()}),
        json!({"RecordAnyTime": "often"}),
    ] {
        reject(&series_route, change);
    }
    client.post(format!("/LiveTv/SeriesTimers/{}", random_id()), saved, 404);

    // Cancelling one airing keeps it cancelled. Recording it on its own brings it back.
    let timer_of_owned = || timers()["Items"].find("ProgramId", owned_id).clone();
    let cancelled = timer_of_owned();
    let cancelled_id = cancelled["Id"].str();
    delete(&format!("/LiveTv/Timers/{cancelled_id}"), 204);
    assert_eq!(recorded(), [repeat_id, other_channel_id]);
    missing_timer(&client, cancelled_id);
    let owned_route = format!("/LiveTv/Programs/{owned_id}");
    assert!(!get(&owned_route).has("TimerId"));
    post("/LiveTv/Timers", json!({"ProgramId": owned_id}));
    let single = timer_of_owned();
    assert!(!single.has("SeriesTimerId") && single["Id"] != cancelled_id);
    delete(&format!("/LiveTv/Timers/{}", single["Id"].str()), 204);
    assert_eq!(recorded(), [repeat_id, other_channel_id]);
    assert!(!get(&owned_route).has("TimerId"));
    post("/LiveTv/Timers", json!({"ProgramId": owned_id}));

    // Series timers need a title and a channel, unless any channel will do.
    for body in [
        json!({}),
        json!({"Name": " ", "ChannelId": news, "RecordAnyTime": true}),
        json!({"Name": "Late News", "RecordAnyTime": true}),
        json!({"Name": "Late News", "ChannelId": "nope", "RecordAnyTime": true}),
        json!({"Name": "Late News", "ChannelId": news}),
        json!({"ProgramId": random_id(), "RecordAnyTime": true}),
    ] {
        reject("/LiveTv/SeriesTimers", body);
    }
    post(
        "/LiveTv/SeriesTimers",
        json!({"Name": "Late News", "ChannelId": news, "RecordAnyTime": true, "Priority": 5,
            "ChannelName": "ignored", "Id": "ignored"}),
    );
    let all = listed("/LiveTv/SeriesTimers");
    assert_eq!(names(&all), ["Late News", "Night Shift"]);
    let by_priority = listed("/LiveTv/SeriesTimers?sortBy=Priority&sortOrder=Descending");
    assert_eq!(names(&by_priority), ["Night Shift", "Late News"]);
    get("/LiveTv/SeriesTimers?sortOrder=Sideways");
    let late = all["Items"].find("Name", "Late News")["Id"].str();
    assert_eq!(names(&listed(&format!("/LiveTv/Timers?seriesTimerId={late}"))), ["Late News"]);
    sid.into()
}
