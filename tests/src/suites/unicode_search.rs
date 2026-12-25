//! Unicode title normalization, ranking, sorting and NFO refreshes.

use std::path::Path;

use crate::harness::media::{fixture, link};
use crate::harness::*;

const CAFE: &str = "Cafe\u{301} Noir";
const CAFE_NIGHT: &str = "Cafe\u{301} 星夜";
const CAFE_DAY: &str = "Cafe\u{301} 星昼";
const ANGSTROM: &str = "A\u{30a}ngstro\u{308}m";
const DESERET_UPPER: &str = "𐐀𐐂𐐃";
const DESERET_LOWER: &str = "𐐨𐐪𐐫";

/// Every title, in the order the server sorts them. Jellyfin 12.4 writes every script in Latin
/// letters to sort it.
const TITLES: [&str; 16] = [
    "１２３４",
    "The Áncora",
    CAFE,
    DESERET_UPPER,
    "An Éclair",
    "Éperdument",
    "İstanbul",
    "L’été",
    "Moon-Light",
    "Moonlight",
    "Σίσυφος",
    "Straße",
    "A 星港",
    "星海灯塔",
    "星の海",
    "The 中文星海灯",
];

const SEARCHES: [(&str, &[&str]); 22] = [
    ("cafe", &[CAFE]),
    ("café", &[CAFE]),
    ("Cafe\u{301} noir", &[CAFE]),
    ("l ete", &["L’été"]),
    ("lete", &["L’été"]),
    ("moonlight", &["Moon-Light", "Moonlight"]),
    ("moon light", &["Moon-Light"]),
    ("istanbul", &["İstanbul"]),
    ("EPERDUMENT", &["Éperdument"]),
    ("ancora", &["The Áncora"]),
    ("ΣΊΣΥΦΟΣ", &["Σίσυφος"]),
    ("ΣΊΣΥΦ", &["Σίσυφος"]),
    ("σισυφος", &["Σίσυφος"]),
    ("STRAẞE", &["Straße"]),
    (DESERET_UPPER, &[DESERET_UPPER]),
    (DESERET_LOWER, &[DESERET_UPPER]),
    ("文星海", &["The 中文星海灯"]),
    ("星海灯", &["星海灯塔", "The 中文星海灯"]),
    ("海灯", &["星海灯塔", "The 中文星海灯"]),
    ("２３４", &["１２３４"]),
    ("xyzzy", &[]),
    ("***", &TITLES),
];

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    remove(audio);
    // The files are created in an order unrelated to their titles.
    for index in 0..TITLES.len() {
        link(&movie, media.join(format!("{}.mp4", TITLES[(index * 7 + 5) % TITLES.len()])));
    }
    remove(movie);

    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let items = |more: &str| client.get(format!("/Items?includeItemTypes=Movie{more}"));
    let names = |page: &Json| Json::from(page["Items"].col("Name"));
    let expect = |more: &str, expected: &[&str]| {
        let page = items(&format!("&limit=100{more}"));
        assert_eq!(names(&page), *expected, "{more}");
        assert_eq!(page["TotalRecordCount"], expected.len(), "{more}");
    };
    let search = |term: &str, expected: &[&str]| expect(&format!("&searchTerm={}", quote(term)), expected);

    expect("", &TITLES);
    expect("&sortBy=SortName", &TITLES);
    let mut reversed = TITLES;
    reversed.reverse();
    // Jellyfin 12.4 ignores sortOrder unless sortBy names an order.
    expect("&sortBy=SortName&sortOrder=Descending", &reversed);
    for (term, expected) in SEARCHES {
        search(term, expected);
    }
    for (term, expected) in [("ΣΊΣΥΦΟΣ", &["Σίσυφος"][..]), ("星海灯", &["星海灯塔", "The 中文星海灯"])]
    {
        let page = client.get(format!("/Search/Hints?searchTerm={}&limit=100", quote(term)));
        assert_eq!(page["TotalRecordCount"], expected.len(), "{term}");
        assert_eq!(Json::from(page["SearchHints"].col("Name")), *expected, "{term}");
    }
    for (start, name) in ["星海灯塔", "The 中文星海灯"].into_iter().enumerate() {
        let page = items(&format!("&searchTerm={}&startIndex={start}&limit=1", quote("星海灯")));
        assert_eq!(names(&page), [name]);
        assert_eq!(page["TotalRecordCount"], 2);
    }

    // NFO titles are searched and sorted the same way after each refresh, under the same id.
    let target = link(&media.join("Moonlight.mp4"), media.join("NFO target.mp4"));
    client.refresh();
    let id = items("&limit=100")["Items"].sole("Name", "NFO target")["Id"].clone();
    let nfo = target.with_extension("nfo");
    let title = |title: &str| write(&nfo, format!("<movie><title>{title}</title></movie>"));
    let renamed = |name: &str| {
        client.refresh();
        let detail = client.get(format!("/Items/{}", id.str()));
        assert!(detail["Id"] == id && detail["Name"] == name, "{detail}");
    };
    let after_digits = |expected: &[&str]| {
        assert_eq!(names(&items("&limit=100")).arr()[1..=expected.len()], *expected, "{expected:?}");
    };

    title("The Ångström Reel");
    renamed("The Ångström Reel");
    search("angstrom reel", &["The Ångström Reel"]);
    search(ANGSTROM, &["The Ångström Reel"]);
    search("nfo target", &[]);
    after_digits(&["The Áncora", "The Ångström Reel"]);

    title(CAFE_NIGHT);
    renamed(CAFE_NIGHT);
    search("cafe 星夜", &[CAFE_NIGHT]);
    search("angstrom", &[]);
    after_digits(&["The Áncora", CAFE, CAFE_NIGHT, DESERET_UPPER]);

    // Jelly remembers a file that has rested for a moment, and must still notice the next edit.
    pause(3100);
    client.refresh();
    let revisions = "SELECT count(*) FROM nfo_revisions";
    let revisions = database(directory.join("test.db")).query_row(revisions, [], |row| row.get::<_, i64>(0));
    assert_eq!(revisions.unwrap(), 1);
    // This edit keeps the size and the modification time.
    assert_eq!(CAFE_NIGHT.len(), CAFE_DAY.len());
    let before = modified(&nfo);
    title(CAFE_DAY);
    set_modified(&nfo, before);
    assert_eq!(modified(&nfo), before);
    renamed(CAFE_DAY);
    search("星昼", &[CAFE_DAY]);
    search("星夜", &[]);

    remove(&nfo);
    renamed("NFO target");
    search("nfo target", &["NFO target"]);
    search("cafe 星夜", &[]);
    let mut titles = TITLES.to_vec();
    titles.insert(10, "NFO target");
    expect("", &titles);
}
