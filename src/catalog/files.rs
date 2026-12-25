//! Books and photo albums are scoped to an explicitly configured library.
//! A scan uses the same walk as the audio/video catalog, including its symlink policy.
use super::{ApiResult, App, Browse, User, Value, blank_user_data, contains, json};
use std::{collections::BTreeMap, path::Path};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Index {
    roots: Vec<(String, String, String)>,
    rows: BTreeMap<String, File>,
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
    pub(crate) size: i64,
    pub(crate) tag: String,
}

fn id(library: &str, root: &str, path: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("{library}\0{root}\0{path}").as_bytes(),
    )
    .simple()
    .to_string()
}

impl Index {
    pub(crate) async fn new(app: &App) -> sqlx::Result<Self> {
        let roots = sqlx::query_as("SELECT f.id,f.kind,p.value FROM virtual_folders f JOIN json_each(f.paths) p WHERE f.kind IN ('books','homevideos')")
            .fetch_all(&app.db).await?;
        Ok(Self {
            roots,
            ..Self::default()
        })
    }

    pub(crate) fn add(&mut self, path: &Path, kind: &str, size: i64, modified: i64) {
        if path
            .components()
            .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
        {
            return;
        }
        for (library, collection, root) in &self.roots {
            if (collection == "books") != (kind == "Book") || !path.starts_with(root) {
                continue;
            }
            // Book libraries are flat. Photo albums follow directories.
            let mut current = path;
            while let Some(folder) = current.parent() {
                let Some(relative) = current.to_str() else {
                    break;
                };
                let key = id(library, root, relative);
                if self.rows.contains_key(&key) {
                    break;
                }
                let album = current != path;
                let child = folder != Path::new(root) && kind != "Book";
                let name = if album {
                    current.file_name()
                } else {
                    current.file_stem()
                };
                let tag = Uuid::new_v5(
                    &Uuid::NAMESPACE_URL,
                    format!("{key}:{size}:{modified}").as_bytes(),
                )
                .simple()
                .to_string();
                self.rows.insert(
                    key.clone(),
                    File {
                        id: key,
                        library: library.clone(),
                        root: root.clone(),
                        parent: if child {
                            id(library, root, folder.to_str().unwrap())
                        } else {
                            library.clone()
                        },
                        name: name.unwrap_or_default().to_string_lossy().into_owned(),
                        path: relative.into(),
                        size: if album { 0 } else { size },
                        tag,
                        kind: if album {
                            "PhotoAlbum"
                        } else if kind == "Book" {
                            "Book"
                        } else {
                            "Photo"
                        }
                        .into(),
                    },
                );
                if !child {
                    break;
                }
                current = folder;
            }
        }
    }

    pub(crate) async fn save(self, app: &App) -> sqlx::Result<()> {
        if self.roots.is_empty()
            && !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM library_files)")
                .fetch_one(&app.db)
                .await?
        {
            return Ok(());
        }
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM library_files")
            .execute(&mut *tx)
            .await?;
        for row in self.rows.into_values() {
            sqlx::query(
                "INSERT INTO library_files(id,library,root,parent,kind,name,path,size,tag)
                SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9 WHERE EXISTS (SELECT 1 FROM virtual_folders WHERE id=?2)",
            )
            .bind(row.id)
            .bind(row.library)
            .bind(row.root)
            .bind(row.parent)
            .bind(row.kind)
            .bind(row.name)
            .bind(row.path)
            .bind(row.size)
            .bind(row.tag)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }
}

impl File {
    fn visible(&self, user: &User) -> bool {
        user.sees_folder(&self.library)
            && user.sees_unrated(if self.kind == "Book" { "Book" } else { "Other" })
    }

    pub(crate) fn container(&self) -> String {
        Path::new(&self.path)
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
    }

    pub(super) fn dto(&self, app: &App) -> Value {
        let folder = self.kind == "PhotoAlbum";
        let mut value = json!({
            "Id":self.id,"ServerId":app.server_id,"Name":self.name,"SortName":crate::library::sort_name(&self.name),
            "ParentId":self.parent,"Type":self.kind,"MediaType":if folder {"Unknown"} else {&self.kind},
            "IsFolder":folder,"LocationType":"FileSystem","DisplayPreferencesId":self.id,
            "UserData":blank_user_data(&self.id),"Etag":self.tag,"ImageTags":{},"BackdropImageTags":[],
            "ImageBlurHashes":{},"Genres":[],"GenreItems":[],"Studios":[],"People":[],"ProviderIds":{}
        });
        if !folder {
            value["Container"] = json!(self.container());
        }
        if self.kind == "Photo" {
            value["ImageTags"]["Primary"] = json!(self.tag);
        }
        value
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
    Ok(rows.iter().filter(|file| file.visible(user)).count())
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

pub(super) async fn list(
    app: &App,
    user: &User,
    q: &Browse,
    latest: bool,
) -> ApiResult<Option<Value>> {
    let parent = q.parent_id.replace('-', "").to_ascii_lowercase();
    let only = |asked: &str, own: &str| {
        !asked.is_empty() && asked.split(',').all(|value| contains(own, value))
    };
    let global = parent.is_empty()
        && (only(&q.include_item_types, "Book,Photo,PhotoAlbum")
            || q.include_item_types.is_empty() && only(&q.media_types, "Book,Photo"));
    if !global && (parent.is_empty() || !sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM virtual_folders WHERE id=?1 AND kind IN ('books','homevideos')
            UNION ALL SELECT 1 FROM active_library_files WHERE id=?1)")
        .bind(&parent).fetch_one(&app.db).await?) {
        return Ok(None);
    }
    let mut rows = sqlx::query_as::<_,File>(
        "WITH RECURSIVE children(id) AS (
             SELECT id FROM active_library_files WHERE parent=? OR ?
             UNION ALL SELECT d.id FROM active_library_files d JOIN children c ON d.parent=c.id WHERE ?
         ) SELECT * FROM active_library_files WHERE id IN children ORDER BY name,id")
        .bind(parent).bind(global).bind(!global && (q.recursive || latest)).fetch_all(&app.db).await?;
    let term = super::search_key(&q.search_term);
    let ids = q.ids.replace('-', "");
    let excluded = q.exclude_item_ids.replace('-', "");
    rows.retain(|f| {
        f.visible(user)
            && (ids.is_empty() || contains(&ids, &f.id))
            && !contains(&excluded, &f.id)
            && q.allows_type(&f.kind)
            && (q.media_types.is_empty() || contains(&q.media_types, &f.kind))
            && (!latest || f.kind != "PhotoAlbum")
            && (term.is_empty() || super::search_key(&f.name).contains(&term))
    });
    if q.sort_order.eq_ignore_ascii_case("Descending") {
        rows.reverse();
    }
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        rows.len()
    };
    let mut items: Vec<_> = rows
        .into_iter()
        .skip(q.start_index as usize)
        .take(q.limit.unwrap_or(if latest { 20 } else { 100 }).min(500) as usize)
        .map(|f| f.dto(app))
        .collect();
    super::artwork::apply_image_options(&mut items, q.enable_images, &q.enable_image_types);
    if q.enable_user_data == Some(false) {
        for item in &mut items {
            super::strip_user_fields(item);
        }
    }
    Ok(Some(if latest {
        Value::Array(items)
    } else {
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":q.start_index})
    }))
}
