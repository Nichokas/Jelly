//! Books, photos and the folders of home videos, in explicitly configured libraries. The videos
//! themselves are entries like any other, whose parent is one of these folders.
//! A scan uses the same walk as the audio/video catalog, including its symlink policy.
use super::{ApiResult, App, Browse, Page, User, Value, blank_user_data, contains, json};
use axum::Json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};
use uuid::Uuid;

mod epub;

/// What a scan saw of one file.
struct Seen {
    size: i64,
    modified: i64,
}

#[derive(Default)]
pub(crate) struct Index {
    roots: Vec<(String, String, String, bool)>,
    /// Photos and books by path, and the videos that decide which pictures are photos.
    files: BTreeMap<PathBuf, Seen>,
    videos: BTreeMap<PathBuf, HashSet<String>>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct File {
    id: String,
    pub(super) library: String,
    root: String,
    pub(super) parent: String,
    pub(crate) kind: String,
    name: String,
    pub(crate) path: String,
    cover: Option<String>,
    pub(crate) size: i64,
    pub(crate) tag: String,
    modified: i64,
}

fn id(library: &str, root: &str, path: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("{library}\0{root}\0{path}").as_bytes(),
    )
    .simple()
    .to_string()
}

/// The item that shows the contents of `dir`: a folder, or the library at its top.
pub(crate) fn folder_id(library: &str, root: &Path, dir: &Path) -> String {
    if dir == root {
        library.to_owned()
    } else {
        id(library, &root.to_string_lossy(), &dir.to_string_lossy())
    }
}

/// Names Jellyfin takes as artwork of the folder instead of as photos.
const ARTWORK: [&str; 9] = [
    "folder",
    "thumb",
    "landscape",
    "fanart",
    "backdrop",
    "poster",
    "cover",
    "logo",
    "default",
];

fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase()
}

impl Index {
    pub(crate) async fn new(app: &App) -> sqlx::Result<Self> {
        let roots = sqlx::query_as(
            "SELECT f.id,f.kind,p.value,f.options->>'EnablePhotos' IS NOT 0 FROM virtual_folders f JOIN json_each(f.paths) p
             WHERE f.kind IN ('books','homevideos') ORDER BY f.id,p.value",
        )
        .fetch_all(&app.db)
        .await?;
        Ok(Self {
            roots,
            ..Self::default()
        })
    }

    pub(crate) fn add(&mut self, path: &str, kind: &str, size: i64, modified: i64) {
        let path = Path::new(path);
        let hidden = |part: std::path::Component| part.as_os_str().as_encoded_bytes()[0] == b'.';
        if path.components().any(hidden)
            || !self.roots.iter().any(|(_, collection, root, photos)| {
                (collection == "books") == (kind == "Book")
                    && (kind != "Image" || *photos)
                    && path.starts_with(root)
            })
        {
            return;
        }
        if kind == "Movie" {
            let dir = path.parent().unwrap_or(Path::new(""));
            self.videos
                .entry(dir.to_owned())
                .or_default()
                .insert(stem(path));
        } else {
            self.files.insert(path.to_owned(), Seen { size, modified });
        }
    }

    /// Whether a picture is a photo of its own, not artwork of the folder or of a video beside it.
    fn is_photo(&self, path: &Path) -> bool {
        let name = stem(path);
        let videos = path.parent().and_then(|dir| self.videos.get(dir));
        !ARTWORK.iter().any(|art| name.starts_with(art))
            && !videos.is_some_and(|videos| videos.iter().any(|video| name.starts_with(video)))
    }

    /// The rows of the folder `dir` and of those above it, up to its library.
    fn folders(rows: &mut BTreeMap<String, File>, library: &str, root: &str, dir: &Path) {
        for dir in dir.ancestors().take_while(|dir| *dir != Path::new(root)) {
            let (Some(path), Some(name), Some(above)) =
                (dir.to_str(), dir.file_name(), dir.parent())
            else {
                return;
            };
            let id = id(library, root, path);
            if rows.contains_key(&id) {
                return;
            }
            let row = File {
                library: library.to_owned(),
                root: root.to_owned(),
                parent: folder_id(library, Path::new(root), above),
                kind: "Folder".into(),
                name: name.to_string_lossy().into_owned(),
                path: path.to_owned(),
                cover: None,
                size: 0,
                tag: id.clone(),
                modified: 0,
                id,
            };
            rows.insert(row.id.clone(), row);
        }
    }

    fn rows(&self) -> BTreeMap<String, File> {
        let mut rows = BTreeMap::new();
        for (library, collection, root, photos) in &self.roots {
            let books = collection == "books";
            if !books {
                for dir in self.videos.keys().filter(|dir| dir.starts_with(root)) {
                    Self::folders(&mut rows, library, root, dir);
                }
            }
            let mut shelves = HashMap::<&Path, usize>::new();
            for (path, _) in self.files.iter().filter(|_| books) {
                *shelves
                    .entry(path.parent().unwrap_or(Path::new("")))
                    .or_default() += 1;
            }
            for (path, seen) in self.files.iter().filter(|(path, _)| path.starts_with(root)) {
                if !books && (!photos || !self.is_photo(path)) {
                    continue;
                }
                let dir = path.parent().unwrap_or(Path::new(""));
                let text = path.to_string_lossy().into_owned();
                let id = id(library, root, &text);
                let tag = Uuid::new_v5(
                    &Uuid::NAMESPACE_URL,
                    format!("{id}:{}:{}", seen.size, seen.modified).as_bytes(),
                )
                .simple()
                .to_string();
                // Book libraries are flat. Photo albums follow directories.
                let parent = if books {
                    library.clone()
                } else {
                    Self::folders(&mut rows, library, root, dir);
                    folder_id(library, Path::new(root), dir)
                };
                if let Some(album) = rows.get_mut(&parent).filter(|a| a.kind == "Folder") {
                    "PhotoAlbum".clone_into(&mut album.kind);
                    album.cover = Some(text.clone());
                    album.size = seen.size;
                    album.tag.clone_from(&tag);
                    album.modified = seen.modified / 1_000_000_000;
                }
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                let name = if books {
                    // A folder with one book is that book.
                    let folder = (dir != Path::new(root) && shelves.get(dir) == Some(&1))
                        .then(|| dir.file_name())
                        .flatten();
                    crate::naming::book(&folder.map_or(stem, |folder| folder.to_string_lossy()))
                } else {
                    stem.into_owned()
                };
                let row = File {
                    library: library.clone(),
                    root: root.clone(),
                    parent,
                    kind: if books { "Book" } else { "Photo" }.into(),
                    name,
                    path: text,
                    cover: None,
                    size: seen.size,
                    tag,
                    modified: seen.modified / 1_000_000_000,
                    id,
                };
                rows.insert(row.id.clone(), row);
            }
        }
        rows
    }

    pub(crate) async fn save(self, app: &App) -> sqlx::Result<()> {
        if self.roots.is_empty()
            && !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM library_files)")
                .fetch_one(&app.db)
                .await?
        {
            return Ok(());
        }
        let mut rows = self.rows();
        epub::scan(app, &mut rows).await?;
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM library_files")
            .execute(&mut *tx)
            .await?;
        for row in rows.into_values() {
            sqlx::query(
                "INSERT INTO library_files(id,library,root,parent,kind,name,search_name,sort_name,path,cover,size,tag,modified)
                SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13 WHERE EXISTS (SELECT 1 FROM virtual_folders WHERE id=?2)",
            )
            .bind(row.id)
            .bind(row.library)
            .bind(row.root)
            .bind(row.parent)
            .bind(row.kind)
            .bind(&row.name)
            .bind(crate::library::title_keys(&row.name).0)
            .bind(crate::library::sort_name(&row.name))
            .bind(row.path)
            .bind(row.cover)
            .bind(row.size)
            .bind(row.tag)
            .bind(row.modified)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("DELETE FROM epub_metadata WHERE tag NOT IN (SELECT tag FROM library_files WHERE kind='Book')")
            .execute(&mut *tx).await?;
        tx.commit().await
    }
}

/// The file rows a list may show.
#[derive(Clone)]
pub(super) struct Files {
    /// The visible libraries, as a JSON list of ids.
    libraries: String,
    kinds: Vec<&'static str>,
    /// The list is of one of these libraries or of a folder in it.
    pub inside: bool,
}

/// Lets a list show books, photos and folders when the request and the account allow them.
pub(super) async fn prepare(app: &App, user: &User, q: &mut Browse, page: &Page) -> ApiResult<()> {
    if !matches!(page, Page::Library | Page::Hints | Page::Latest) {
        return Ok(());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id,kind FROM virtual_folders
         WHERE kind IN ('books','homevideos') AND options->>'Enabled'=1",
    )
    .fetch_all(&app.db)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let parent = q.parent_id.replace('-', "").to_ascii_lowercase();
    let inside = !parent.is_empty()
        && (rows.iter().any(|(id, _)| *id == parent)
            || sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM active_library_files WHERE id=?)")
                .bind(&parent)
                .fetch_one(&app.db)
                .await?);
    // Global rows of the latest media hold only what plays.
    if !inside && (!parent.is_empty() || matches!(page, Page::Latest)) {
        return Ok(());
    }
    let kinds: Vec<_> = [
        ("Book", "Book"),
        ("Photo", "Photo"),
        ("PhotoAlbum", "Unknown"),
        ("Folder", "Unknown"),
    ]
    .into_iter()
    .filter(|(kind, media)| {
        q.allows_type(kind) && (q.media_types.is_empty() || contains(&q.media_types, media))
    })
    .map(|(kind, _)| kind)
    .collect();
    if kinds.is_empty() && !inside {
        return Ok(());
    }
    let visible: Vec<_> = rows
        .iter()
        .filter(|(id, kind)| {
            user.sees_folder(id)
                && user.sees_unrated(if kind == "books" { "Book" } else { "Other" })
        })
        .map(|(id, _)| id)
        .collect();
    q.hierarchy.files = Some(Files {
        libraries: json!(visible).to_string(),
        kinds,
        inside,
    });
    Ok(())
}

/// Adds the file rows to the `catalog` of a list, or only those in the JSON list `ids`.
pub(super) fn append(sql: &mut QueryBuilder<Sqlite>, q: &Browse, ids: Option<&str>) {
    let Some(files) = &q.hierarchy.files else {
        return;
    };
    sql.push(
        " UNION ALL SELECT NULL,id,name,search_name,NULL,sort_name,kind,parent,NULL,NULL,NULL,NULL,NULL
        FROM active_library_files WHERE library IN (SELECT value FROM json_each(",
    )
    .push_bind(files.libraries.clone())
    .push(")) AND kind IN (SELECT value FROM json_each(")
    .push_bind(json!(files.kinds).to_string())
    .push("))");
    if super::music::pushed_search(q) {
        sql.push(" AND instr(search_name,")
            .push_bind(q.search_term.clone())
            .push(")>0");
    }
    if let Some(ids) = ids {
        sql.push(" AND id IN (SELECT value FROM json_each(")
            .push_bind(ids.to_owned())
            .push("))");
    }
}

/// Restricts a recursive list to what lies below the library or folder `parent`.
pub(super) fn push_tree(sql: &mut QueryBuilder<Sqlite>, parent: &str) {
    sql.push(" AND entry.parent_id IN (WITH RECURSIVE below(id) AS (SELECT ")
        .push_bind(parent.to_owned())
        .push(
            " UNION SELECT d.id FROM active_library_files d JOIN below ON d.parent=below.id
            WHERE d.kind IN ('PhotoAlbum','Folder')) SELECT id FROM below)",
        );
}

/// Replaces the bare rows of files in a list with everything Jellyfin tells about them.
pub(super) async fn attach(
    db: &mut SqliteConnection,
    app: &App,
    user: &User,
    items: &mut [Value],
) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|item| {
            matches!(
                item["Type"].as_str(),
                Some("Book" | "Photo" | "PhotoAlbum" | "Folder")
            )
        })
        .filter_map(|item| item["Id"].as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let ids = json!(ids).to_string();
    #[derive(sqlx::FromRow)]
    struct Details {
        #[sqlx(flatten)]
        file: File,
        author: Option<String>,
        overview: Option<String>,
    }
    let files: Vec<Details> = sqlx::query_as(
        "SELECT f.*,e.author,e.overview FROM active_library_files f
         LEFT JOIN epub_metadata e USING(tag) WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(&ids)
    .fetch_all(&mut *db)
    .await?;
    let albums: HashMap<String, (String, i64)> =
        sqlx::query_as::<_, (String, String, i64)>(sqlx::AssertSqlSafe(format!(
            "SELECT id,name,(SELECT count(*) FROM active_library_files c WHERE c.parent=f.id)
            +(SELECT count(*) FROM entries e WHERE e.parent_id=f.id AND e.kind='Video'{})
         FROM active_library_files f WHERE kind IN ('PhotoAlbum','Folder') AND (id IN (
            SELECT value FROM json_each(?1)) OR id IN (SELECT parent FROM active_library_files
            WHERE id IN (SELECT value FROM json_each(?1))))",
            user.visible("e.id", "?2")
        )))
        .bind(&ids)
        .bind(user.visibility())
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .map(|(id, name, children)| (id, (name, children)))
        .collect();
    let files: HashMap<_, _> = files
        .iter()
        .map(|details| (details.file.id.as_str(), details))
        .collect();
    for item in items {
        let Some(Details {
            file,
            author,
            overview,
        }) = item["Id"].as_str().and_then(|id| files.get(id))
        else {
            continue;
        };
        let state = item["UserData"].take();
        *item = file.dto(app, user);
        item["UserData"] = state;
        if let Some(author) = author {
            item["People"] = json!([{"Name": author, "Type": "Author"}]);
        }
        if let Some(overview) = overview {
            item["Overview"] = json!(overview);
        }
        if let Some((_, children)) = albums.get(&file.id) {
            item["ChildCount"] = json!(children);
        } else if file.kind == "Photo"
            && let Some((name, _)) = albums.get(&file.parent)
        {
            item["Album"] = json!(name);
            item["AlbumId"] = json!(file.parent);
        }
    }
    Ok(())
}

impl File {
    fn visible(&self, user: &User) -> bool {
        user.sees_folder(&self.library)
            && user.sees_unrated(if self.kind == "Book" { "Book" } else { "Other" })
    }

    fn is_folder(&self) -> bool {
        matches!(self.kind.as_str(), "PhotoAlbum" | "Folder")
    }

    /// The file whose contents an album or a photo shows as its primary image.
    pub(crate) fn picture(&self) -> Option<&str> {
        match self.kind.as_str() {
            "Photo" => Some(&self.path),
            _ => self.cover.as_deref(),
        }
    }

    pub(crate) fn container(&self) -> String {
        Path::new(&self.path)
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
    }

    pub(super) fn dto(&self, app: &App, user: &User) -> Value {
        let folder = self.is_folder();
        let mut value = json!({
            "Id":self.id,"ServerId":app.server_id,"Name":self.name,
            "SortName":crate::library::sort_name(&self.name),"Path":app.root.join(&self.path),
            "ParentId":self.parent,"Type":self.kind,"MediaType":if folder {"Unknown"} else {&self.kind},
            "LocationType":"FileSystem","DisplayPreferencesId":self.id,"ChannelId":Value::Null,
            "UserData":blank_user_data(&self.id),"Etag":self.tag,"ImageTags":{},"BackdropImageTags":[],
            "ImageBlurHashes":{},"Genres":[],"GenreItems":[],"Studios":[],"People":[],"ProviderIds":{},
            "PlayAccess":if user.can_play() { "Full" } else { "None" },
            "CanDelete":false,
            "CanDownload":!folder && user.can_download(app)
        });
        if folder {
            value["IsFolder"] = json!(true);
        }
        if self.modified > 0 {
            value["DateCreated"] = json!(super::dto::date(crate::dates::utc(
                crate::dates::from_seconds(self.modified)
            )));
        }
        if self.picture().is_some() {
            value["ImageTags"]["Primary"] = json!(self.tag);
            super::artwork::describe_photo(&mut value, &self.tag);
        }
        value
    }

    pub(super) async fn detail(&self, app: &App, user: &User) -> ApiResult<Value> {
        let mut item = [self.dto(app, user)];
        let mut db = app.db.acquire().await?;
        attach(&mut db, app, user, &mut item).await?;
        let [mut item] = item;
        let favorite: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM entity_favorites WHERE user_id=? AND entity_id=?)",
        )
        .bind(&user.id)
        .bind(&self.id)
        .fetch_one(&mut *db)
        .await?;
        item["UserData"]["IsFavorite"] = json!(favorite);
        drop(db);
        crate::user_data::overlay(app, user, &self.id, &mut item["UserData"]).await?;
        Ok(item)
    }
}

/// Count visible file libraries and their contents without loading individual files.
pub(super) async fn counts(app: &App, user: &User) -> ApiResult<(i64, i64)> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT f.id, f.kind, count(d.id) FROM virtual_folders f
         LEFT JOIN active_library_files d ON d.library=f.id
         WHERE f.kind IN ('books','homevideos') AND f.options->>'Enabled'=1 GROUP BY f.id",
    )
    .fetch_all(&app.db)
    .await?;
    let (mut total, mut books) = (0, 0);
    for (id, kind, count) in rows {
        if !user.sees_folder(&id) {
            continue;
        }
        total += 1;
        let library_books = kind == "books";
        if user.sees_unrated(if library_books { "Book" } else { "Other" }) {
            total += count;
            if library_books {
                books += count;
            }
        }
    }
    Ok((total, books))
}

/// Visible files and albums directly in `parent`.
pub(crate) async fn children(app: &App, user: &User, parent: &str) -> ApiResult<usize> {
    let rows: Vec<File> = sqlx::query_as("SELECT * FROM active_library_files WHERE parent=?")
        .bind(parent)
        .fetch_all(&app.db)
        .await?;
    let videos: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM entries e WHERE e.parent_id=?1 AND e.kind='Video'{}",
        user.visible("e.id", "?2")
    )))
    .bind(parent)
    .bind(user.visibility())
    .fetch_one(&app.db)
    .await?;
    Ok(rows.iter().filter(|file| file.visible(user)).count() + videos as usize)
}

pub(crate) async fn get(app: &App, user: &User, id: &str) -> ApiResult<Option<File>> {
    Ok(
        sqlx::query_as::<_, File>("SELECT * FROM active_library_files WHERE id=?")
            .bind(id.replace('-', "").to_ascii_lowercase())
            .fetch_optional(&app.db)
            .await?
            .filter(|f| f.visible(user)),
    )
}

/// The newest home videos, books and albums of a library or folder. An album stands in for the
/// photos in it when it has several new ones, unless the client asks for each one.
pub(super) async fn latest(app: &App, user: &User, mut q: Browse) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(20) as usize;
    let grouped = q.group_items != Some(false);
    q.exclude_item_types.push_str(",PhotoAlbum,Folder");
    q.recursive = true;
    q.sort_by = "DateCreated,SortName".into();
    q.sort_order = "Descending,Descending".into();
    q.limit = Some(500);
    let fields = std::mem::replace(&mut q.fields, "ParentId".into());
    let page = Box::pin(super::browse(app, user, q.clone(), Page::Library)).await?;
    // Each entry has the album, if any, and the newest item. More photos make it show the album.
    let mut shown: Vec<(&str, &str, usize)> = Vec::new();
    for item in page["Items"].as_array().into_iter().flatten() {
        if shown.len() >= limit {
            break;
        }
        let id = item["Id"].as_str().unwrap_or_default();
        let album = item["AlbumId"]
            .as_str()
            .filter(|_| grouped && item["Type"] == "Photo")
            .unwrap_or(id);
        match shown.iter_mut().find(|(known, ..)| *known == album) {
            Some((.., count)) => *count += 1,
            None => shown.push((album, id, 1)),
        }
    }
    let ids: Vec<&str> = shown
        .into_iter()
        .map(|(album, id, count)| if count > 1 { album } else { id })
        .collect();
    if ids.is_empty() {
        return Ok(Json(json!([])));
    }
    let chosen = Browse {
        ids: ids.join(","),
        fields,
        enable_images: q.enable_images,
        enable_image_types: q.enable_image_types,
        image_type_limit: q.image_type_limit,
        enable_user_data: q.enable_user_data,
        ..Default::default()
    };
    let Json(mut page) = Box::pin(super::browse(app, user, chosen, Page::Library)).await?;
    Ok(Json(page["Items"].take()))
}
