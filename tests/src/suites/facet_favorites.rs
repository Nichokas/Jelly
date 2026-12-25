//! Favorite genres, people and studios respect the limits of users and libraries.

use std::path::Path;

use super::library_access;
use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    write(
        movie.with_extension("nfo"),
        "<movie><title>Film</title><genre>Drama</genre>\
         <actor><name>Ada</name></actor><studio>Test</studio></movie>",
    );
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let admin = server.login("viewer", &password);
    let account = json!({"Name": "restricted", "Password": password});
    let created = admin.post("/Users/New", account, 200).json();
    let user = format!("/Users/{}", created["Id"].str());
    let viewer = server.login("restricted", &password);
    let policy = admin.get(&user)["Policy"].merged(library_access::open());
    let hidden = policy.merged(json!({"EnableAllFolders": false, "EnabledFolders": []}));
    let favorite = |row: Json| row["UserData"]["IsFavorite"].truthy();

    let mut routes = Vec::new();
    for kind in ["Genre", "Studio", "Person"] {
        let listing = format!("/Items?recursive=true&includeItemTypes={kind}");
        let row = admin.get(&listing)["Items"].only().clone();
        let item = row["Id"].str();
        let mark = format!("/UserFavoriteItems/{item}");
        let endpoint = format!("/{kind}s");
        let named = format!("{endpoint}/{}", row["Name"].str());
        let detail = format!("/Items/{item}");
        assert!(admin.call("POST", &mark, 200).json()["IsFavorite"].truthy());
        assert!(favorite(admin.get(format!("{listing}&isFavorite=true"))["Items"][0].clone()));
        assert_eq!(admin.get(format!("{endpoint}?isFavorite=true&limit=0"))["TotalRecordCount"], 1);
        assert!(!favorite(viewer.get(&detail)));
        assert!(viewer.get(format!("{endpoint}?isFavorite=true")).items().is_empty());
        assert!(favorite(admin.get(&named)));
        assert!(!admin.call("DELETE", &mark, 200).json()["IsFavorite"].truthy());
        assert_eq!(admin.get(format!("{endpoint}?isFavorite=false"))["Items"][0]["Id"], item);
        assert!(viewer.call("POST", &mark, 200).json()["IsFavorite"].truthy());
        let data = format!("/UserItems/{item}/UserData");
        routes.push((listing, mark, [detail, named, data]));
    }

    admin.post(format!("{user}/Policy"), hidden, 204);
    for (listing, mark, details) in &routes {
        assert!(viewer.get(listing).items().is_empty());
        for path in details {
            viewer.call("GET", path, 404);
        }
        viewer.call("DELETE", mark, 404);
    }
    admin.post(format!("{user}/Policy"), policy, 204);
    for (_, _, [detail, ..]) in &routes {
        assert!(favorite(viewer.get(detail)));
    }
}
