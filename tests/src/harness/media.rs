//! Generated films, songs and pictures, and readers for what the server returns.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Json, copy, hard_link, mkdir, output, pause, read, run, write};

pub const MOVIE_NFO: &str = r#"<movie>
    <title>El jardín</title><originaltitle>Garden</originaltitle>
    <year>2024</year><premiered>2024-02-02</premiered><plot>A &amp; B</plot>
    <rating>7.2</rating><mpaa>PG</mpaa><genre>Mystery</genre><genre>Drama</genre>
    <studio>Example Studios</studio><tag>Rain</tag>
    <actor><name>Alex Doe</name><role>Sam</role></actor><director>Jo Doe</director>
    <uniqueid type="imdb">tt1234567</uniqueid>
</movie>"#;

pub const RED: [u8; 3] = [255, 0, 0];
pub const LIME: [u8; 3] = [0, 255, 0];
pub const BLUE: [u8; 3] = [0, 0, 255];

/// An ffmpeg command that overwrites its output and prints only errors.
pub fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-v", "error", "-y"]);
    command
}

/// Runs ffmpeg with these arguments, split at spaces, and one output file.
#[track_caller]
pub fn make(arguments: &str, output: impl AsRef<Path>) {
    run(ffmpeg().args(arguments.split_whitespace()).arg(output.as_ref()));
}

/// `media/` with a six-second film and a two-second song. Returns both paths.
#[track_caller]
pub fn fixture(media: impl AsRef<Path>) -> (PathBuf, PathBuf) {
    let media = mkdir(media);
    let (movie, audio) = (media.join("A film.mp4"), media.join("Track.flac"));
    make("-f lavfi -i testsrc2=size=160x90:rate=12 -t 6 -c:v libx264 -pix_fmt yuv420p", &movie);
    make("-f lavfi -i sine=frequency=440 -t 2", &audio);
    (movie, audio)
}

/// Draws a plain picture, in the format its extension names, and returns its bytes.
#[track_caller]
pub fn picture(path: impl AsRef<Path>, color: &str, size: &str) -> Vec<u8> {
    make(&format!("-f lavfi -i color={color}:s={size} -frames:v 1 -threads 1"), &path);
    read(path)
}

#[track_caller]
pub fn poster(path: impl AsRef<Path>) -> Vec<u8> {
    picture(path, "blue", "64x96")
}

/// `ffprobe -show_streams` plus any other options, for bytes in memory.
#[track_caller]
pub fn probe(data: &[u8], options: &[&str]) -> Json {
    let mut command = Command::new("ffprobe");
    command.args(["-v", "error", "-of", "json", "-show_streams"]).args(options).args(["-i", "pipe:0"]);
    Json::parse(&output(&mut command, data)).expect("ffprobe prints JSON")
}

/// Decodes an encoded picture into width, height and RGB bytes.
#[track_caller]
pub fn decode(image: &[u8]) -> (usize, usize, Vec<u8>) {
    let stream = probe(image, &["-select_streams", "v:0"])["streams"][0].clone();
    let mut command = Command::new("ffmpeg");
    command.args([
        "-v", "error", "-threads", "1", "-i", "pipe:0", "-threads", "1", "-f", "rawvideo", "-pix_fmt", "rgb24",
        "pipe:1",
    ]);
    (stream["width"].int() as usize, stream["height"].int() as usize, output(&mut command, image))
}

/// Width, height and centre colour of a picture.
#[track_caller]
pub fn pixel(image: &[u8]) -> (usize, usize, [u8; 3]) {
    let (width, height, rgb) = decode(image);
    let offset = 3 * ((height / 2) * width + width / 2);
    (width, height, rgb[offset..offset + 3].try_into().unwrap())
}

/// The width and height that a PNG declares.
#[track_caller]
pub fn png_size(image: &[u8]) -> (u32, u32) {
    assert!(image.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
    let side = |at: usize| u32::from_be_bytes(image[at..at + 4].try_into().unwrap());
    (side(16), side(20))
}

pub fn near(actual: [u8; 3], expected: [u8; 3]) -> bool {
    actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) < 40)
}

fn quiet_film(path: &Path) {
    make(
        "-f lavfi -i testsrc2=size=160x90:rate=12 -f lavfi -i sine=frequency=330 -t 4 -map 0:v -map 1:a \
          -c:v libx264 -pix_fmt yuv420p -c:a aac -metadata:s:a:0 language=eng",
        path,
    );
}

/// A four-second film with English sound, or a copy of `source`.
#[track_caller]
pub fn video(path: impl AsRef<Path>, source: Option<&Path>) {
    mkdir(path.as_ref().parent().unwrap());
    match source {
        // A hard link would share its timestamps, and Jellyfin orders such ties differently
        // after every scan. Separate copies give "latest" one correct order.
        Some(source) => {
            pause(1100);
            copy(source, path);
        }
        None => quiet_film(path.as_ref()),
    }
}

#[track_caller]
pub fn song(path: impl AsRef<Path>, title: &str, track: u32, frequency: u32) {
    mkdir(path.as_ref().parent().unwrap());
    let tags = [
        "artist=Example Artist",
        "album_artist=Example Artist",
        "album=Example Album",
        "genre=Soundtrack",
        "disc=1",
        "date=2022",
    ];
    let mut command = ffmpeg();
    command.args(["-f", "lavfi", "-i", &format!("sine=frequency={frequency}"), "-t", "3", "-c:a", "flac"]);
    command.args(["-metadata", &format!("title={title}"), "-metadata", &format!("track={track}")]);
    run(command.args(tags.iter().flat_map(|tag| ["-metadata", tag])).arg(path.as_ref()));
}

/// `media/` with films, extras, a series and an album. The comparisons with Jellyfin share it.
#[track_caller]
pub fn library(root: &Path) -> PathBuf {
    let media = root.join("media");
    let movies = mkdir(media.join("movies"));
    let base = movies.join("Alpha River (2024).mp4");
    video(&base, None);
    for name in ["Beta Crossing (2020).mp4", "Gamma Lake.mp4"] {
        video(movies.join(name), Some(&base));
    }
    write(
        movies.join("Alpha River (2024).nfo"),
        r#"<movie>
<title>Alpha River</title><originaltitle>Alpha Original</originaltitle>
<year>2024</year><premiered>2024-02-02</premiered><plot>Alpha plot</plot>
<rating>7.2</rating><mpaa>PG</mpaa><genre>Drama</genre><genre>Mystery</genre>
<studio>Example Studios</studio><tag>Rain</tag>
<actor><name>Alex Doe</name><role>Sam</role></actor><director>Jo Doe</director>
<uniqueid type="imdb">tt1234567</uniqueid>
</movie>"#,
    );
    write(
        movies.join("Beta Crossing (2020).nfo"),
        "<movie><title>Beta Crossing</title><year>2020</year><premiered>2020-05-05</premiered>\
         <genre>Comedy</genre><studio>Example Studios</studio><tag>Sun</tag><rating>5.1</rating><mpaa>G</mpaa></movie>",
    );
    write(movies.join("Alpha River (2024).eng.srt"), "1\n00:00:01,000 --> 00:00:02,000\nHello\n");
    let art = poster(movies.join("Alpha River (2024)-poster.png"));

    let feature = movies.join("Feature");
    for name in [
        "Feature.mp4",
        "Feature-trailer.mp4",
        "trailers/Promo.mp4",
        "extras/Clip.mp4",
        "behind the scenes/Behind.mp4",
        "featurettes/Outtake.mp4",
    ] {
        video(feature.join(name), Some(&base));
    }
    write(
        feature.join("Feature.nfo"),
        "<movie><title>Feature</title><year>2023</year><premiered>2023-03-03</premiered>\
         <genre>Drama</genre><studio>Feature Studios</studio><tag>Rain</tag><rating>8.1</rating><mpaa>PG-13</mpaa></movie>",
    );

    let series = media.join("tv/The Pilots (2026)");
    for (name, title, season, episode) in [
        ("Season 01/The Pilots - S01E01 - Pilot", "Pilot", 1, 1),
        ("Season 01/The Pilots - S01E02 - Second Pilot", "Second Pilot", 1, 2),
        ("S00E01 - Behind the scenes", "Behind the scenes", 0, 1),
    ] {
        video(series.join(format!("{name}.mp4")), Some(&base));
        write(
            series.join(format!("{name}.nfo")),
            format!(
                "<episodedetails><title>{title}</title><season>{season}</season><episode>{episode}</episode></episodedetails>"
            ),
        );
    }
    write(
        series.join("tvshow.nfo"),
        "<tvshow><title>The Pilots</title><year>2026</year><genre>Drama</genre><studio>Pilot Studios</studio></tvshow>",
    );
    write(series.join("poster.png"), art);

    let album = media.join("music/Example Artist/Example Album");
    song(album.join("01 - First Song.flac"), "First Song", 1, 440);
    song(album.join("02 - Second Song.flac"), "Second Song", 2, 550);
    song(album.join("03 - Finale.flac"), "Finale", 3, 660);
    media
}

/// Links `movie` into a new place in the library, creating its folder.
#[track_caller]
pub fn link(movie: &Path, path: impl AsRef<Path>) -> PathBuf {
    mkdir(path.as_ref().parent().unwrap());
    hard_link(movie, &path);
    path.as_ref().to_path_buf()
}

/// A one-chapter book.
#[track_caller]
pub fn epub(path: impl AsRef<Path>, title: &str) {
    use std::io::Write;

    use zip::write::SimpleFileOptions;
    let mut book = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    // Readers identify the format by an uncompressed first entry.
    book.start_file("mimetype", SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored))
        .unwrap();
    book.write_all(b"application/epub+zip").unwrap();
    let package = format!(
        r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="id">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title><dc:creator>Ann Author</dc:creator>
<dc:description>A day at sea.</dc:description><dc:identifier id="id">e2e-book</dc:identifier><dc:language>en</dc:language></metadata>
<manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="c1"/></spine></package>"#
    );
    let container = r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    let chapter = r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head>
<body><p>Chapter one.</p></body></html>"#;
    for (name, text) in [("META-INF/container.xml", container), ("content.opf", &package), ("c1.xhtml", chapter)] {
        book.start_file(name, SimpleFileOptions::default()).unwrap();
        book.write_all(text.as_bytes()).unwrap();
    }
    book.finish().unwrap();
}
