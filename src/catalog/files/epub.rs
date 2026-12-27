use super::{App, BTreeMap, File, HashMap};
use futures_util::TryStreamExt;
use std::io::{BufReader, Read};
use zip::unstable::read::ZipIterable;

#[derive(Default)]
struct Book {
    title: Option<String>,
    author: Option<String>,
    overview: Option<String>,
}

fn read(file: std::fs::File) -> Option<Book> {
    let mut archive = ZipIterable::try_new(BufReader::new(file), Default::default()).ok()?;
    let mut xml = |name: &str| {
        let files = archive.files().ok()?;
        // A damaged archive can claim far more files than any book holds.
        let entry = files
            .by_ref()
            .take(usize::from(u16::MAX))
            .find_map(|entry| entry.ok().filter(|e| e.name_raw() == name.as_bytes()))?;
        let file = entry
            .with_reader(files.reader_mut(), Default::default())
            .ok()?;
        let mut text = String::new();
        const LIMIT: u64 = 1024 * 1024;
        let size = file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
        (size <= LIMIT as usize).then_some(text)
    };
    let container = xml("META-INF/container.xml")?;
    let document = roxmltree::Document::parse(&container).ok()?;
    let path = document
        .descendants()
        .find(|n| n.has_tag_name("rootfile"))?
        .attribute("full-path")?;
    let package = xml(path)?;
    let document = roxmltree::Document::parse(&package).ok()?;
    let metadata = document
        .root_element()
        .children()
        .find(|n| n.has_tag_name("metadata"))?;
    let field = |name: &str| {
        metadata
            .children()
            .filter(|n| n.has_tag_name(("http://purl.org/dc/elements/1.1/", name)))
            .filter_map(|n| n.text())
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Some(Book {
        title: field("title"),
        author: field("creator"),
        overview: field("description"),
    })
}

pub(super) async fn scan(app: &App, rows: &mut BTreeMap<String, File>) -> sqlx::Result<()> {
    let mut pending: HashMap<_, _> = rows
        .values_mut()
        .filter(|row| row.kind == "Book" && row.container() == "epub")
        .map(|row| (row.tag.clone(), row))
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let mut known =
        sqlx::query_as::<_, (String, Option<String>)>("SELECT tag,title FROM epub_metadata")
            .fetch(&app.db);
    while let Some((tag, title)) = known.try_next().await? {
        if let Some(row) = pending.remove(&tag)
            && let Some(title) = title
        {
            row.name = title;
        }
    }
    drop(known);
    let mut changed: Vec<_> = pending.into_values().collect();
    changed.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    for batch in changed.chunks_mut(32) {
        let scanner = app.clone();
        let paths: Vec<_> = batch.iter().map(|row| row.path.clone()).collect();
        let books = tokio::task::spawn_blocking(move || {
            paths
                .iter()
                .map(|path| {
                    let opened = crate::stream::open_media_file(&scanner.media_dir, path);
                    opened.ok().map(|(file, _)| read(file).unwrap_or_default())
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| sqlx::Error::Io(error.into()))?;
        let mut tx = app.db.begin().await?;
        for (row, book) in batch.iter_mut().zip(books) {
            // A file that cannot be opened now is tried again by the next scan. A damaged one is kept
            // as empty, so that scans do not read it from disk again until it changes.
            let Some(book) = book else { continue };
            sqlx::query(
                "INSERT OR REPLACE INTO epub_metadata(tag,title,author,overview) VALUES (?,?,?,?)",
            )
            .bind(&row.tag)
            .bind(&book.title)
            .bind(book.author)
            .bind(book.overview)
            .execute(&mut *tx)
            .await?;
            if let Some(title) = book.title {
                row.name = title;
            }
        }
        tx.commit().await?;
    }
    Ok(())
}
