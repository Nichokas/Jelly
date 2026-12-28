use super::*;

pub(super) fn provision(owner: &Device, admin: &str, child: &str, ids: &BTreeMap<String, String>) {
    owner.post(
        "/Playlists",
        json!({
            "Name": "Double bill", "UserId": admin, "MediaType": "Video", "IsPublic": false,
            "Users": [{"UserId": child, "CanEdit": true}], "Ids": [ids["Beta"], ids["Alpha"], ids["Beta"]]
        }),
    );
    owner.call("POST", &format!("/Collections?name=Pair&isLocked=true&ids={},{}", ids["Alpha"], ids["Beta"]));
}

pub(super) fn snapshot(owner: &Device) -> Json {
    let group = |kind| owner.get(&format!("/Items?recursive=true&includeItemTypes={kind}"))["Items"].only().clone();
    let playlist = group("Playlist");
    let path = format!("/Playlists/{}", playlist["Id"].str());
    let collection = group("BoxSet");
    let id = collection["Id"].str();
    let mut members = owner.get(&format!("/Items?parentId={id}"))["Items"].col("Name");
    members.sort_by_key(Json::to_string);
    json!({
        "Playlist": playlist["Name"],
        "Access": owner.get(&path).pick(&["OpenAccess", "Shares"]),
        "Entries": owner.get(&format!("{path}/Items"))["Items"].col("Name"),
        "Collection": collection["Name"],
        "Locked": owner.get(&format!("/Items/{id}"))["LockData"],
        "Members": members
    })
}
