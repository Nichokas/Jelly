//! Library options applied to existing files on the next scan.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::harness::media::{ffmpeg, link};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let episode = mkdir(media.join("Shows/North")).join("North S01E01.mkv");
    let captions = directory.join("captions.srt");
    write(&captions, "1\n00:00:00,000 --> 00:00:01,000\nHello\n");
    output(
        ffmpeg()
            .args(["-f", "lavfi", "-i", "testsrc2=size=160x90:rate=12", "-i"])
            .arg(captions)
            .args([
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-metadata",
                "title=The crossing",
                "-metadata",
                "season_number=3",
                "-metadata",
                "episode_id=7",
            ])
            .arg(&episode),
        b"",
    );
    link(&episode, media.join("Movies/River/River.mkv"));
    link(&episode, media.join("Movies/River/extras/Clip.mkv"));
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let folders = client.get("/Library/VirtualFolders");
    let save = |kind: &str, options: Json| {
        let id = &folders.sole("CollectionType", kind)["ItemId"];
        client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id": id, "LibraryOptions": options}), 204);
        client.refresh();
    };
    let item =
        |kind: &str| client.get(format!("/Items?includeItemTypes={kind}&fields=MediaStreams"))["Items"].only().clone();
    let original = item("Episode");
    assert_eq!(original["IndexNumber"], 1);
    assert_eq!(original["MediaStreams"].len(), 2);
    save(
        "tvshows",
        json!({"EnableEmbeddedTitles":true, "EnableEmbeddedEpisodeInfos":true, "AllowEmbeddedSubtitles":"AllowImage"}),
    );
    let tagged = item("Episode");
    assert_eq!(tagged["Name"], "The crossing");
    assert_eq!(tagged["ParentIndexNumber"], 3);
    assert_eq!(tagged["IndexNumber"], 7);
    assert_eq!(tagged["MediaStreams"].len(), 1);
    assert_eq!(item("Season")["IndexNumber"], 3);
    let movie = item("Movie");
    assert_eq!(movie["Name"], "River");
    assert_eq!(movie["MediaStreams"].len(), 2);
    let extras = || client.get(format!("/Items/{}/SpecialFeatures", movie["Id"].str()));
    assert_eq!(extras().only()["Name"], "Clip");
    for (titles, extras_too) in [(false, true), (true, false), (true, true), (false, false)] {
        save("movies", json!({"EnableEmbeddedTitles":titles, "EnableEmbeddedExtrasTitles":extras_too}));
        let name = |embedded: bool, file: &'static str| if embedded { "The crossing" } else { file };
        assert_eq!(item("Movie")["Name"], name(titles, "River"));
        assert_eq!(extras().only()["Name"], name(titles && extras_too, "Clip"));
    }
    save("tvshows", json!({"AllowEmbeddedSubtitles":"AllowText"}));
    assert_eq!(item("Episode")["MediaStreams"], original["MediaStreams"]);
    assert_eq!(item("Episode")["Name"], original["Name"]);
    assert_eq!(item("Season")["IndexNumber"], 1);
    let special = media.join("Shows/North/North S00E01.mkv");
    link(&episode, &special);
    save("tvshows", json!({"SeasonZeroDisplayName":"Bonus"}));
    let seasons = client.get("/Items?includeItemTypes=Season");
    assert_eq!(seasons.items().iter().find(|season| season["IndexNumber"] == 0).unwrap()["Name"], "Bonus");
    std::fs::remove_file(special).unwrap();
    link(&episode, media.join("Shows/North Season 2/North S02E01.mkv"));
    save("tvshows", json!({"EnableAutomaticSeriesGrouping":false}));
    let series = || client.get("/Items?includeItemTypes=Series")["Items"].clone();
    assert_eq!(series().len(), 2);
    save("tvshows", json!({"AllowEmbeddedSubtitles":"AllowNone"}));
    assert_eq!(series().len(), 1);
    let episodes = client.get("/Items?includeItemTypes=Episode&fields=MediaStreams");
    assert_eq!(episodes.items().len(), 2);
    for row in episodes.items() {
        assert_eq!(row["SeriesId"], series()[0]["Id"]);
        assert_eq!(row["MediaStreams"].len(), 1);
    }
    for id in [1, 2] {
        link(&episode, media.join(format!("Shows/South [tmdbid={id}]/South S01E01.mkv")));
    }
    client.refresh();
    assert_eq!(series().len(), 3);

    // A show keeps its identity and its name when another folder of it appears.
    let north = series().sole("Name", "North")["Id"].clone();
    client.call("POST", format!("/UserFavoriteItems/{}", north.str()), 200);
    link(&episode, media.join("Series/North/North S03E01.mkv"));
    client.refresh();
    let kept = series().sole("Name", "North").clone();
    assert_eq!(kept["Id"], north);
    assert_eq!(kept["UserData"]["IsFavorite"], true);
    for number in [2, 3] {
        link(&episode, media.join(format!("Shows/Sur [tmdbid=1]/Sur S01E0{number}.mkv")));
        client.refresh();
        assert_eq!(series().col("Name"), ["North", "South [tmdbid=1]", "South [tmdbid=2]"]);
    }

    // Nor does it split while the folder that names it is out of reach.
    let allow = |mode| {
        std::fs::set_permissions(media.join("Shows/North"), PermissionsExt::from_mode(mode)).unwrap();
        client.refresh();
        series().sole("Name", "North")["Id"].clone()
    };
    assert_eq!(allow(0o000), north);
    assert_eq!(allow(0o755), north);
}
