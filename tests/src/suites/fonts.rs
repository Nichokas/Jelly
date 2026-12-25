//! Subtitle fallback fonts, served from real font files under `media/.jelly/Fonts`.

use std::path::{Path, PathBuf};

use crate::harness::*;

const TTF: [&str; 2] =
    ["/usr/share/fonts/truetype/noto/NotoMono-Regular.ttf", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"];
const OTF: [&str; 1] = ["/usr/share/fonts/opentype/urw-base35/NimbusSans-Regular.otf"];

fn installed(candidates: &[&str]) -> PathBuf {
    let found = candidates.iter().find(|path| Path::new(path).is_file());
    found.unwrap_or_else(|| panic!("none of these fonts is installed: {candidates:?}")).into()
}

pub fn run(directory: &Path) {
    let media = mkdir(directory.join("media"));
    let password = secret();
    let (ttf, otf) = (installed(&TTF), installed(&OTF));
    let outside = directory.join("Outside.ttf");
    copy(&ttf, &outside);

    let server = Launch::new(directory, &password).start();
    let guest = server.anonymous();
    let listing = "/FallbackFont/Fonts";
    let font = |name: &str| format!("{listing}/{name}");
    guest.call("GET", listing, 401);
    guest.call("GET", font(ttf.file_name().unwrap().to_str().unwrap()), 401);
    let client = server.login("viewer", &password);
    assert!(client.get(listing).arr().is_empty());

    // With no folder, 12.4 sends no Content-Type, outside the documented font/* response.
    let missing = client.request("GET", font("Missing.ttf")).send().unwrap();
    assert!(missing.status == 200 && missing.body.is_empty());
    assert_eq!(missing.header("Content-Type"), None);

    let fonts = mkdir(media.join(".jelly/Fonts"));
    client.call("GET", font("Missing.ttf"), 404);
    copy(&ttf, fonts.join("Sans.ttf"));
    copy(&otf, fonts.join("Serif.OTF"));
    write(fonts.join("readme.txt"), "not a font");
    mkdir(fonts.join("Folder.ttf"));
    symlink(&outside, fonts.join("Link.ttf"));

    let found = client.get(listing);
    assert_eq!(found.col("Name"), ["Sans.ttf", "Serif.OTF"].map(Json::from));
    for (entry, source) in found.iter().zip([&ttf, &otf]) {
        assert_eq!(entry["Size"], read(source).len());
        for key in ["DateCreated", "DateModified"] {
            parse_time(entry[key].str());
        }
    }
    for (name, source, mime) in
        [("Sans.ttf", &ttf, "font/ttf"), ("Serif.OTF", &otf, "font/otf"), ("sans.TTF", &ttf, "font/ttf")]
    {
        let reply = client.fetch(font(name));
        assert_eq!(reply.headers.media_type(), mime);
        assert!(reply.body == read(source), "{name}");
    }
    for name in [
        "Link.ttf",
        "Folder.ttf",
        "readme.txt",
        "Missing.ttf",
        "..%2FOutside.ttf",
        "%2E%2E%2F%2E%2E%2FOutside.ttf",
        "..%5C..%5COutside.ttf",
        "%2Fetc%2Fpasswd",
        "Sans.ttf%00",
    ] {
        client.call("GET", font(name), 404);
    }

    // A symlinked font folder is ignored as a whole.
    remove_dir(media.join(".jelly"));
    let real = mkdir(directory.join("RealFonts"));
    copy(&ttf, real.join("Sans.ttf"));
    symlink(&real, mkdir(media.join(".jelly")).join("Fonts"));
    assert!(client.get(listing).arr().is_empty());
    client.call("GET", font("Sans.ttf"), 404);
}
