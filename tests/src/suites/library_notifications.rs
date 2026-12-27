//! Scan notifications, which the server sends after a 30-second batching window.

use std::path::Path;

use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let guest = client.post("/Users/New", json!({"Name": "limited", "Password": password}), 200).json();
    let policy = guest["Policy"].merged(json!({"EnableAllFolders": false, "EnabledFolders": []}));
    client.post(format!("/Users/{}/Policy", guest["Id"].str()), policy, 204);
    let listen = |client: &Client| {
        let listener = Listener::open(&server.address, "/socket", &[("X-Emby-Token", client.token())]);
        assert_eq!(listener.status, 101);
        listener
    };
    let mut limited = listen(&server.login("limited", &password));
    let items = client.get("/Items?recursive=true&includeItemTypes=Movie,Audio")["Items"].clone();
    let initial = |kind: &str| items.sole("Type", kind)["Id"].clone();
    let listener = listen(&client);
    remove(audio);
    link(&movie, media.join("Added.mp4"));
    client.refresh();
    let added = client.get("/Items?recursive=true&searchTerm=Added")["Items"].only()["Id"].clone();
    let updates = || {
        let mut changes = listener.of_type("LibraryChanged");
        changes.retain(|message| message["Data"]["ItemsAdded"].arr().contains(&added));
        changes
    };
    wait_until(secs(40), "the scan notification", || !updates().is_empty());
    let [update] = &updates()[..] else { panic!("one notification, not {:?}", updates()) };
    let update = &update["Data"];
    assert_eq!(update["IsEmpty"], false);
    assert_eq!(update["ItemsRemoved"], [initial("Audio")]);
    assert!(update["FoldersAddedTo"].truthy() && update["FoldersRemovedFrom"].truthy(), "{update}");
    assert!(!update["ItemsAdded"].arr().contains(&initial("Movie")));

    // A user without that library hears nothing, although the socket works.
    limited.send(json!({"MessageType": "KeepAlive"}));
    pause(500);
    assert!(!limited.of_type("KeepAlive").is_empty() && limited.of_type("LibraryChanged").is_empty());
}
