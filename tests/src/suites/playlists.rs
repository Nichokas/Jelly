//! Playlist order, stable entries, sharing between accounts, concurrent edits and persistence.

use std::path::Path;

use uuid::Uuid;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const CATALOG: &str = "/Items?includeItemTypes=Playlist";

/// Whether the fields of a list row all repeat those of the detail page.
fn repeats(row: &Json, detail: &Json) -> bool {
    row.obj().iter().all(|(key, value)| detail[key] == value)
}

pub fn run(directory: &Path) {
    let (_, audio) = fixture(directory.join("media"));
    let (password, guest_password) = (secret(), secret());
    let missing = Uuid::new_v4().simple().to_string();
    let dashed = |id: &str| Uuid::parse_str(id).unwrap().to_string();

    let server = Launch::new(directory, &password).start();
    let owner = server.login("viewer", &password);
    let first_id = |kind: &str| owner.get(format!("/Items?includeItemTypes={kind}"))["Items"][0]["Id"].clone();
    let (track, film) = (first_id("Audio"), first_id("Movie"));
    let (track, film) = (track.str(), film.str());
    let me = owner.get("/Users/Me");
    let owner_id = me["Id"].str();
    owner.call("POST", format!("/UserFavoriteItems/{track}"), 200);
    server.anonymous().post("/Playlists", json!({"Name": "Denied"}), 401);
    let count = |client: &Client, query: &str| client.get(format!("{CATALOG}{query}"))["TotalRecordCount"].int();
    assert_eq!(count(&owner, ""), 0);
    // Jellyfin 12.4 skips ids it does not know.
    let request = json!({"Name": "Private", "Ids": [track, missing, film, dashed(track)],
        "UserId": dashed(owner_id), "IsPublic": false});
    let created = owner.post("/Playlists", request, 200).json();
    let playlist = created["Id"].str();
    let path = format!("/Playlists/{playlist}");
    let detail = format!("/Items/{playlist}");
    let items = format!("{path}/Items");
    let users = format!("{path}/Users");
    assert_eq!(owner.get(&path), json!({"ItemIds": [track, film, track], "OpenAccess": false, "Shares": []}));
    assert_eq!(owner.get(format!("{users}/{owner_id}")), json!({"UserId": owner_id, "CanEdit": true}));
    assert_eq!(owner.get(&users), json!([]));
    let header = owner.get(&detail);
    assert!(header["Name"] == "Private" && header["Type"] == "Playlist" && header["ChildCount"] == 3, "{header}");
    let listed = owner.get(format!("{CATALOG}&searchTerm=priv"))["Items"].only().clone();
    assert!(repeats(&listed, &header), "{listed} {header}");
    let folder = owner.get("/UserViews")["Items"].sole("CollectionType", "playlists").clone();
    assert_eq!(owner.get(format!("{detail}/Ancestors")), [&folder]);
    assert_eq!(owner.get(format!("/Items?parentId={}", folder["Id"].str()))["Items"], [&listed]);
    assert_eq!(owner.get(format!("{detail}/Collections"))["TotalRecordCount"], 0);
    assert!(owner.get(format!("{detail}/Similar")).items().is_empty());
    owner.call("GET", format!("/Items/{missing}/Collections"), 404);

    // Adding to the end and adding at a position stop at the same size.
    let full = owner.post("/Playlists", json!({"Name": "Full", "Ids": vec![track; 4096]}), 200).json();
    let full = format!("/Playlists/{}", full["Id"].str());
    let add = |count: usize, place: &str, status| {
        let ids = vec![track; count].join(",");
        owner.call("POST", format!("{full}/Items?ids={ids}{place}"), status);
    };
    // 4,096 and four times 1,476 make 10,000.
    for _ in 0..4 {
        add(1476, "", 204);
    }
    add(1, "", 400);
    add(1, "&position=0", 400);
    add(1, "&position=10000", 400);
    assert_eq!(owner.get(format!("{full}/Items?limit=1"))["TotalRecordCount"], 10_000);
    for query in ["", "?limit=10000"] {
        let page = owner.get(format!("{full}/Items{query}"));
        assert_eq!(page.items().len(), 2_000);
        assert_eq!(page["TotalRecordCount"], 10_000);
    }
    assert_eq!(owner.get(format!("{full}/Items?startIndex=9999")).items().len(), 1);
    owner.call("DELETE", full.replace("/Playlists/", "/Items/"), 204);

    let favorite = format!("/UserFavoriteItems/{playlist}");
    let user_data = format!("/UserItems/{playlist}/UserData");
    let mark = |client: &Client, method: &str| client.call(method, &favorite, 200).json()["IsFavorite"].bool();
    assert_eq!(header["UserData"]["IsFavorite"], false);
    assert_eq!(count(&owner, "&isFavorite=true"), 0);
    assert!(mark(&owner, "POST"));
    assert_eq!(owner.get(&user_data)["IsFavorite"], true);
    assert_eq!(count(&owner, "&isFavorite=false"), 0);
    let marked = owner.get(format!("{CATALOG}&filters=IsFavorite"))["Items"].only().clone();
    assert!(repeats(&marked, &owner.get(&detail)) && marked["UserData"]["IsFavorite"] == true, "{marked}");
    assert!(!owner.get(format!("{CATALOG}&enableUserData=false"))["Items"][0].has("UserData"));

    // Each entry has its own ID, so two entries of one track stay apart.
    let entries = |client: &Client| -> Vec<(String, String)> {
        let page = client.get(&items);
        let entry = |row: &Json| (row["Id"].str().into(), row["PlaylistItemId"].str().into());
        page.items().iter().map(entry).collect()
    };
    let [first, middle, last]: [_; 3] = entries(&owner).try_into().unwrap();
    let mut distinct = vec![&first.1, &middle.1, &last.1, track, film];
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 5);
    let page = owner.get(format!("{items}?startIndex=1&limit=1&fields=MediaSources&fields=MediaStreams"));
    assert!(page["StartIndex"] == 1 && page["TotalRecordCount"] == 3, "{page}");
    let row = page["Items"].only();
    assert!(row["Id"] == middle.0 && row["PlaylistItemId"] == middle.1, "{row}");
    assert!(row["MediaSources"][0]["Id"] == film && row["MediaStreams"].truthy(), "{row}");
    owner.call("POST", format!("{items}?ids={film}&ids={track}&position=1"), 204);
    let order = entries(&owner);
    let order_ids: Vec<_> = order.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(order_ids, [track, film, track, film, track]);
    assert!(order[0] == first && order[3..] == [middle.clone(), last.clone()], "{order:?}");
    owner.call("POST", format!("{items}/{}/Move/0", last.1), 204);
    assert_eq!(entries(&owner), [std::slice::from_ref(&last), &order[..4]].concat());
    owner.call("DELETE", format!("{items}?entryIds={},{}", order[1].1, order[2].1), 204);
    let kept = [last.clone(), first.clone(), middle.clone()];
    assert_eq!(entries(&owner), kept);
    // Jellyfin 12.4 skips the ids it does not know.
    owner.call("POST", format!("{items}?ids={missing}"), 204);
    owner.call("DELETE", format!("{items}?entryIds={missing}"), 204);
    owner.call("POST", format!("{items}/{}/Move/9", first.1), 204);
    assert_eq!(entries(&owner), [last.clone(), middle.clone(), first.clone()]);
    owner.post(&path, json!({"Name": "Renamed", "Ids": [film, track, track], "Users": null, "IsPublic": null}), 204);
    let kept = [middle.clone(), last.clone(), first.clone()];
    assert_eq!(entries(&owner), kept);
    assert_eq!(owner.get(&detail)["Name"], "Renamed");
    assert_eq!(owner.get(&items)["Items"][1]["UserData"]["IsFavorite"], true);
    let mix = owner.get(format!("{path}/InstantMix?limit=1&enableUserData=false"));
    assert!(mix["Items"].only()["Id"] == track && !mix["Items"][0].has("UserData"), "{mix}");
    server.stop();

    let server = Launch::new(directory, &guest_password).user("guest").start();
    let owner = server.client(owner.token());
    let guest = server.login("guest", &guest_password);
    let guest_me = guest.get("/Users/Me");
    let guest_id = guest_me["Id"].str();
    let member = format!("{users}/{guest_id}");
    assert_eq!(entries(&owner), kept);
    assert_eq!(count(&guest, ""), 0);
    guest.call("POST", &favorite, 404);
    guest.call("GET", &user_data, 404);
    assert!(!guest.get("/UserViews").items().contains(&folder));
    let (mixed, collections, similar) =
        (format!("{path}/InstantMix"), format!("{detail}/Collections"), format!("{detail}/Similar"));
    for route in [&path, &items, &users, &member, &detail, &mixed, &collections, &similar] {
        guest.call("GET", route, 404);
    }
    guest.post("/Playlists", json!({"Name": "Spoof", "UserId": owner_id}), 403);
    guest.call("GET", format!("{items}?userId={owner_id}"), 403);
    guest.call("POST", format!("{items}?ids={film}&userId={owner_id}"), 403);

    owner.post(&member, json!({"CanEdit": false}), 204);
    let read_only = json!({"UserId": guest_id, "CanEdit": false});
    assert_eq!(owner.get(&users), [&read_only]);
    assert_eq!(guest.get(&member), read_only);
    assert_eq!(guest.get(CATALOG)["Items"][0]["Id"], playlist);
    assert_eq!(guest.get(&user_data)["IsFavorite"], false);
    assert_eq!(owner.get(&user_data)["IsFavorite"], true);
    assert!(mark(&guest, "POST"));
    assert!(!mark(&owner, "DELETE"));
    assert_eq!(count(&guest, "&isFavorite=true"), 1);
    assert_eq!(count(&owner, "&isFavorite=true"), 0);
    assert_eq!(guest.get(&items)["Items"][1]["UserData"]["IsFavorite"], false);
    guest.call("GET", &users, 403);
    guest.post(&member, json!({"CanEdit": true}), 403);
    guest.call("POST", format!("{items}?ids={track}"), 403);
    guest.call("POST", format!("{items}?ids={track}&position=99"), 403);
    guest.call("POST", format!("{items}/{}/Move/0", first.1), 403);
    guest.call("DELETE", format!("{items}?entryIds={}", last.1), 403);
    guest.post(&path, json!({"Name": "Denied"}), 403);

    owner.post(&member, json!({"CanEdit": true}), 204);
    assert_eq!(guest.get(&member)["CanEdit"], true);
    // Jellyfin 12.4 reads a missing permission as no permission.
    owner.post(&member, json!({"CanEdit": null}), 204);
    assert_eq!(guest.get(&member)["CanEdit"], false);
    owner.post(&member, json!({"CanEdit": true}), 204);
    // Unlike in Jellyfin 12.4, only the owner decides who sees a playlist.
    guest.post(&path, json!({"IsPublic": true}), 403);
    guest.post(&path, json!({"Users": []}), 403);
    guest.call("DELETE", &member, 403);
    assert_eq!(owner.get(&member)["CanEdit"], true);
    // Clients send the visibility along with a new name.
    guest.post(&path, json!({"Name": "Renamed by guest", "IsPublic": false}), 204);
    assert_eq!(owner.get(&detail)["Name"], "Renamed by guest");
    guest.call("DELETE", &detail, 403);
    guest.call("POST", format!("{items}?ids={film}"), 204);
    let saved = entries(&guest);
    let (added, before) = saved.split_last().unwrap();
    assert!(before == kept && added.0 == film, "{saved:?}");
    // Jellyfin 12.4 does not check the people a playlist is shared with.
    owner.post(&path, json!({"Users": [{"UserId": guest_id, "CanEdit": true}, {"UserId": missing}]}), 204);
    assert_eq!(guest.get(&member)["CanEdit"], true);
    assert_eq!(entries(&guest), saved);
    server.stop();

    let server = Launch::new(directory, &password).start();
    let (owner, guest) = (server.client(owner.token()), server.client(guest.token()));
    assert!(entries(&guest) == saved && guest.get(&member)["CanEdit"] == true);
    owner.call("DELETE", &member, 204);
    guest.call("GET", &items, 404);
    guest.call("GET", &user_data, 404);
    assert_eq!(count(&guest, "&isFavorite=true"), 0);
    owner.post(&path, json!({"IsPublic": true, "Ids": null}), 204);
    assert!(guest.get(&path)["OpenAccess"] == true && entries(&guest) == saved);
    guest.call("POST", format!("{items}?ids={track}"), 403);
    owner.post(&path, json!({"IsPublic": false, "Users": [read_only]}), 204);
    assert_eq!(owner.get(&path)["Shares"], [&read_only]);
    owner.post(&path, json!({"Users": []}), 204);
    guest.call("GET", &path, 404);

    let second = owner.call("POST", format!("/Playlists?name=Second&ids={track},{film}&mediaType=Video"), 200).json();
    let other = second["Id"].str();
    let other_path = format!("/Playlists/{other}");
    // Without a body the playlist is private, as in Jellyfin 12.4.
    guest.call("GET", &other_path, 404);
    owner.post(&other_path, json!({"IsPublic": true}), 204);
    assert_eq!(guest.get(&other_path)["ItemIds"], [track, film]);
    owner.post(&other_path, json!({"Name": "Road-Trip"}), 204);
    assert_eq!(count(&owner, "&searchTerm=road%20trip"), 1);
    // Playlists sharing media are similar, but only playlists the caller can see are listed.
    let found = owner.get(format!("{similar}?limit=12"));
    assert!(found["Items"].only()["Id"] == other && found["TotalRecordCount"] == 1, "{found}");
    assert_eq!(owner.get(format!("/Items/{other}/Similar"))["Items"].only()["Id"], playlist);
    let nothing = json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0});
    assert_eq!(guest.get(format!("/Items/{other}/Similar")), nothing);
    assert_eq!(guest.get(format!("/Items/{other}/Collections"))["TotalRecordCount"], 0);
    guest.call("GET", &similar, 404);
    guest.call("GET", &collections, 404);
    assert_eq!(owner.get(format!("{CATALOG}&limit=1&startIndex=1"))["Items"][0]["Id"], other);
    // An item id removes every copy in this playlist. An entry id from another playlist has no effect.
    owner.call("POST", format!("{other_path}/Items?ids={track},{film}"), 204);
    let copies = owner.get(format!("{other_path}/Items"));
    let film_entry = copies["Items"][1]["PlaylistItemId"].str();
    let ids = format!("{},{},{}", dashed(track).to_uppercase(), dashed(film_entry).to_uppercase(), first.1);
    owner.call("DELETE", format!("{other_path}/Items?entryIds={ids}"), 204);
    let remaining = owner.get(format!("{other_path}/Items"));
    assert_eq!(remaining["Items"].only()["PlaylistItemId"], copies["Items"][3]["PlaylistItemId"]);
    owner.call("POST", format!("{other_path}/Items?ids={track}"), 204);
    assert_eq!(owner.get(&other_path)["ItemIds"], [film, track]);
    assert_eq!(entries(&owner), saved);
    owner.post(&other_path, json!({"Ids": []}), 204);
    std::thread::scope(|scope| {
        for item in [track, film] {
            let (owner, other_path) = (&owner, &other_path);
            scope.spawn(move || owner.call("POST", format!("{other_path}/Items?ids={item}"), 204));
        }
    });
    let both = owner.get(&other_path)["ItemIds"].clone();
    assert!(both == [track, film] || both == [film, track], "{both}");
    owner.call("DELETE", format!("/Items/{other}"), 204);
    owner.call("GET", &other_path, 404);
    owner.call("DELETE", format!("/Items/{film}"), 404);

    remove(audio);
    owner.refresh();
    assert_eq!(entries(&owner), [middle.clone(), added.clone()]);
    // Removing the track left gaps between the surviving films.
    owner.call("POST", format!("{items}?ids={film},{missing},{film}&position=2"), 204);
    let [a, b, third, fourth]: [_; 4] = entries(&owner).try_into().unwrap();
    assert_eq!([a, b], [middle.clone(), added.clone()]);
    assert!(third.0 == film && fourth.0 == film && third.1 != fourth.1);
    owner.call("POST", format!("{items}/{missing}/Move/0"), 204);
    owner.call("POST", format!("{items}/{}/Move/1", fourth.1), 204);
    assert_eq!(entries(&owner), [middle.clone(), fourth.clone(), added.clone(), third.clone()]);
    // An item id moves only its first copy, even when the destination crosses a gap.
    owner.call("POST", format!("{items}/{}/Move/2", dashed(film).to_uppercase()), 204);
    let moved = [fourth, added.clone(), middle, third];
    assert_eq!(entries(&owner), moved);
    owner.call("POST", format!("{items}/{}/Move/2", moved[2].1), 204);
    assert_eq!(entries(&owner), moved);
    owner.call("POST", format!("{items}?ids={film}&position=99"), 204);
    let appended = entries(&owner);
    assert_eq!(appended.len(), 5);
    assert_eq!(appended[..4], moved);

    // A pre-existing negative ordinal must not be mistaken for a temporary one.
    database(directory.join("test.db"))
        .execute("UPDATE playlist_entries SET ordinal=-50 WHERE entry_id=?1", [&appended[0].1])
        .unwrap();
    owner.call("POST", format!("{items}/{}/Move/2", appended[1].1), 204);
    let mut expected = appended;
    expected.swap(1, 2);
    assert_eq!(entries(&owner), expected);

    // Insert by position across a gap, then repeat with ordinals that cannot be shifted safely.
    for ordinal in [50, -1, i64::MAX] {
        let before = entries(&owner);
        let position = before.len() - 1;
        let index = if ordinal < 0 { 0 } else { position };
        database(directory.join("test.db"))
            .execute("UPDATE playlist_entries SET ordinal=?1 WHERE entry_id=?2", (ordinal, &before[index].1))
            .unwrap();
        owner.call("POST", format!("{items}?ids={missing},{film}&position={position}"), 204);
        let mut after = entries(&owner);
        let inserted = after.remove(position);
        assert_eq!(inserted.0, film);
        assert_eq!(after, before);
    }
    database(directory.join("test.db"))
        .execute(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<1000)
         INSERT INTO playlists(id,owner_id,name,media_type,is_public)
         SELECT printf('%032x',n),?1,'List','Audio',0 FROM ids
         LIMIT 1000-(SELECT count(*) FROM playlists WHERE owner_id=?1)",
            [owner_id],
        )
        .unwrap();
    owner.post("/Playlists", json!({"Name":"Another"}), 409);
    guest.post("/Playlists", json!({"Name":"Mine"}), 200);
}
