use super::*;

pub(super) fn provision(owner: &Device, root: &Path) -> Vec<Json> {
    let alpha = &ids(owner)["Alpha Prime"];
    for (index, size) in ["160x90", "320x180", "480x270"].into_iter().enumerate() {
        let image = picture(root.join(format!("backdrop{index}.png")), size);
        owner.upload(&format!("/Items/{alpha}/Images/Backdrop"), &image);
    }
    // Jellyfin can enumerate the same files in different orders. Its database has no image index.
    let source = owner.get(&format!("/Items/{alpha}/Images"));
    let mut backdrops: Vec<_> = source.iter().filter(|row| row["ImageType"] == "Backdrop").cloned().collect();
    backdrops.sort_by_key(|row| row["Width"].int());
    assert_eq!(backdrops.len(), 3);
    for (index, row) in backdrops.iter().enumerate() {
        let position = row["ImageIndex"].int();
        let response = owner.send("GET", &format!("/Items/{alpha}/Images/Backdrop/{position}"), "", None);
        assert_eq!(response.status, 200);
        write(root.join(format!("source{index}.png")), response.body);
    }
    for (item, size) in music(owner).into_iter().zip(["128x128", "96x128"]) {
        let image = picture(root.join(format!("{}.png", item["Type"].str())), size);
        owner.upload(&format!("/Items/{}/Images/Primary", item["Id"].str()), &image);
    }
    backdrops
}

pub(super) fn check(owner: &Device, source: &[Json], alpha: &str, root: &Path, first: &str, second: &str) {
    let verify = |url: String, name: String| {
        let response = owner.send("GET", &url, "", None);
        assert_eq!(response.status, 200, "{url}");
        assert!(response.body == read(root.join(name)), "wrong image at {url}");
    };
    let images = owner.get(&format!("/Items/{alpha}/Images"));
    for (index, original) in source.iter().enumerate() {
        let index = index as i64;
        let info = images.iter().find(|row| row["ImageType"] == "Backdrop" && row["ImageIndex"] == index).unwrap();
        assert_eq!(info["Width"], 160 * (index + 1));
        assert_eq!(info["Height"], 90 * (index + 1));
        assert!(!info["BlurHash"].str().is_empty());
        if original.get("BlurHash").is_some_and(Json::truthy) {
            assert_eq!(info["BlurHash"], original["BlurHash"]);
        }
        verify(format!("/Items/{alpha}/Images/Backdrop/{index}"), format!("source{index}.png"));
    }
    for item in music(owner) {
        verify(format!("/Items/{}/Images/Primary", item["Id"].str()), format!("{}.png", item["Type"].str()));
    }
    for report in [first, second] {
        assert!(report.lines().any(|line| line.trim() == "extra backdrops: 1"), "{report}");
        assert!(report.contains("skipped extra backdrops: 1"), "{report}");
    }
    assert!(first.contains("music images: 2"), "{first}");
    assert!(second.contains("skipped music images: 2"), "{second}");
}
