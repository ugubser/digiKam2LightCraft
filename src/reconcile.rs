//! Reconcile an existing LightCraft library (for example one imported from a Lightroom catalog)
//! with the current digiKam database: which library photos digiKam no longer has, and why.
//!
//! Both sides are only read: digiKam through the database snapshot, LightCraft through its
//! control channel. With `apply`, the result is marked in LightCraft as albums inside one
//! album folder, for the user to review; nothing is removed and no file is touched.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::control::Client;
use crate::source::ImageLocation;

/// Photos added to an album per command.
const ADD_CHUNK: usize = 5_000;

/// How a library photo relates to the digiKam database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Category {
    /// digiKam has the file as an active image: nothing to do.
    Kept,
    /// The file is gone and digiKam's record of it is trashed or removed.
    DeletedInDigikam,
    /// The file is gone and digiKam never had it.
    GoneNotInDigikam,
    /// The file is gone, yet digiKam still lists it as active (its database is behind the disk).
    GoneButActiveInDigikam,
    /// The file is still on disk, but digiKam's record of it is trashed or removed.
    RemovedInDigikamOnDisk,
    /// The file is on disk and digiKam has no record of it.
    NotInDigikamOnDisk,
    /// The file is outside the digiKam roots given: digiKam can't say anything about it.
    OutsideDigikamRoots,
}

impl Category {
    pub const MARKED: [Category; 6] = [
        Category::DeletedInDigikam,
        Category::GoneNotInDigikam,
        Category::GoneButActiveInDigikam,
        Category::RemovedInDigikamOnDisk,
        Category::NotInDigikamOnDisk,
        Category::OutsideDigikamRoots,
    ];

    /// The album the photos of this category are put in.
    pub fn album_name(self) -> &'static str {
        match self {
            Category::Kept => "In digiKam",
            Category::DeletedInDigikam => "Deleted in digiKam (file gone)",
            Category::GoneNotInDigikam => "File gone, never in digiKam",
            Category::GoneButActiveInDigikam => "File gone, digiKam still lists it",
            Category::RemovedInDigikamOnDisk => "Removed in digiKam, file still on disk",
            Category::NotInDigikamOnDisk => "Not in digiKam, file on disk",
            Category::OutsideDigikamRoots => "Outside digiKam's folders",
        }
    }
}

/// A photo of the LightCraft library and its original file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LibraryPhoto {
    pub id: u64,
    pub path: String,
    /// The file is where the library expects it.
    pub present: bool,
}

/// A path as a comparison key: Unicode NFC (macOS file names come back decomposed, databases
/// often store them composed) and lower case (APFS and HFS+ volumes ignore letter case by
/// default, and catalogs disagree on `.JPG` / `.jpg`).
pub fn path_key(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

/// digiKam's images by path key.
#[derive(Default)]
pub struct DigikamIndex {
    active: HashSet<String>,
    removed: HashSet<String>,
    roots: Vec<String>,
}

impl DigikamIndex {
    pub fn new(images: &[ImageLocation], roots: &[PathBuf]) -> Self {
        let mut index = DigikamIndex {
            roots: roots
                .iter()
                .map(|r| {
                    let mut key = path_key(&r.to_string_lossy());
                    if !key.ends_with('/') {
                        key.push('/');
                    }
                    key
                })
                .collect(),
            ..Default::default()
        };
        for image in images {
            let Some(path) = &image.path else { continue };
            let key = path_key(&path.to_string_lossy());
            match image.status {
                1 | 2 => {
                    index.active.insert(key);
                }
                _ => {
                    index.removed.insert(key);
                }
            }
        }
        index
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    pub fn classify(&self, photo: &LibraryPhoto) -> Category {
        let key = path_key(&photo.path);
        if !self.roots.iter().any(|root| key.starts_with(root)) {
            return Category::OutsideDigikamRoots;
        }
        let active = self.active.contains(&key);
        let removed = self.removed.contains(&key);
        match (photo.present, active, removed) {
            (true, true, _) => Category::Kept,
            (true, false, true) => Category::RemovedInDigikamOnDisk,
            (true, false, false) => Category::NotInDigikamOnDisk,
            (false, true, _) => Category::GoneButActiveInDigikam,
            (false, false, true) => Category::DeletedInDigikam,
            (false, false, false) => Category::GoneNotInDigikam,
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Plan {
    /// Photo ids per category, ascending.
    pub photos: BTreeMap<Category, Vec<u64>>,
    /// A few paths per category, to recognise what it holds.
    pub examples: BTreeMap<Category, Vec<String>>,
}

pub fn plan(photos: &[LibraryPhoto], index: &DigikamIndex) -> Plan {
    let mut plan = Plan::default();
    for photo in photos {
        let category = index.classify(photo);
        plan.photos.entry(category).or_default().push(photo.id);
        let examples = plan.examples.entry(category).or_default();
        if category != Category::Kept && examples.len() < 5 {
            examples.push(photo.path.clone());
        }
    }
    for ids in plan.photos.values_mut() {
        ids.sort_unstable();
        ids.dedup();
    }
    plan
}

/// Every photo of the open library with its file, read through the control channel:
///
/// 1. `library.missing` lists the photos whose file is gone;
/// 2. `library.importPreview` of each folder under the roots names, for every file there,
///    the library photo that already has it (it imports nothing);
/// 3. the rest (virtual copies, videos and other files the preview doesn't list, photos
///    outside the roots) is asked one by one with `photo.inspect`.
///
/// Step 3 needs every photo id: the view is switched to All Photographs and everything is
/// selected, then the previous view and selection are put back.
pub fn library_photos(
    client: &mut Client,
    roots: &[PathBuf],
    progress: &mut dyn FnMut(&str),
) -> Result<Vec<LibraryPhoto>> {
    let mut photos: HashMap<u64, LibraryPhoto> = HashMap::new();
    progress("checking which originals are missing");
    for item in array(
        &client.execute("library.missing", json!({}))?,
        "library.missing",
    )? {
        let (Some(id), Some(path)) = (item["id"].as_u64(), item["path"].as_str()) else {
            continue;
        };
        photos.insert(
            id,
            LibraryPhoto {
                id,
                path: path.to_string(),
                present: false,
            },
        );
    }
    for root in roots {
        for batch in preview_batches(root)? {
            progress(&format!("reading {}", batch.label));
            let preview = client.execute("library.importPreview", json!({"paths": batch.paths}))?;
            for candidate in array(&preview["candidates"], "library.importPreview")? {
                if candidate["duplicate"].as_str() != Some("path") {
                    continue;
                }
                let (Some(id), Some(path)) =
                    (candidate["existing"].as_u64(), candidate["path"].as_str())
                else {
                    continue;
                };
                photos.entry(id).or_insert_with(|| LibraryPhoto {
                    id,
                    path: path.to_string(),
                    present: true,
                });
            }
        }
    }
    progress("listing every photo id");
    let all = all_photo_ids(client)?;
    let rest: Vec<u64> = all
        .iter()
        .copied()
        .filter(|id| !photos.contains_key(id))
        .collect();
    for (n, id) in rest.iter().enumerate() {
        if n % 1000 == 0 {
            progress(&format!(
                "inspecting the remaining photos: {n} of {}",
                rest.len()
            ));
        }
        let inspected = client.execute("photo.inspect", json!({"id": id}))?;
        let Some(path) = inspected["source"]["path"].as_str() else {
            continue;
        };
        photos.insert(
            *id,
            LibraryPhoto {
                id: *id,
                path: path.to_string(),
                present: Path::new(path).exists(),
            },
        );
    }
    let all: HashSet<u64> = all.into_iter().collect();
    let mut photos: Vec<LibraryPhoto> = photos
        .into_values()
        .filter(|p| all.contains(&p.id))
        .collect();
    photos.sort_by_key(|p| p.id);
    Ok(photos)
}

struct PreviewBatch {
    label: String,
    paths: Vec<String>,
}

/// One preview per folder directly inside the root, plus one for the files directly in it, so
/// no single reply grows with the whole tree.
fn preview_batches(root: &Path) -> Result<Vec<PreviewBatch>> {
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).with_context(|| format!("list {}", root.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path().to_string_lossy().to_string();
        if entry.file_type()?.is_dir() {
            folders.push(path);
        } else {
            files.push(path);
        }
    }
    folders.sort();
    let mut batches: Vec<PreviewBatch> = folders
        .into_iter()
        .map(|path| PreviewBatch {
            label: path.clone(),
            paths: vec![path],
        })
        .collect();
    if !files.is_empty() {
        files.sort();
        batches.push(PreviewBatch {
            label: format!("files in {}", root.display()),
            paths: files,
        });
    }
    Ok(batches)
}

/// Every photo id of the library (All Photographs), leaving the view, filter and selection as
/// found. A filter bar setting (a year, a rating…) would narrow "select all", so one that is on
/// is put aside meanwhile (`library.toggleFilters`) and brought back. The count is checked
/// against the library's: a partial list would mark a partial result.
fn all_photo_ids(client: &mut Client) -> Result<Vec<u64>> {
    let total = client.execute("library.info", json!({}))?["photos"]
        .as_u64()
        .context("library.info: no photo count")?;
    let before = client.execute("library.state", json!({}))?;
    let mut filter_set_aside = false;
    let result = (|| {
        client.execute("library.source", json!({"kind": "all"}))?;
        let shown = client.execute("library.state", json!({}))?;
        if shown["visibleCount"].as_u64() != Some(total) {
            let toggled = client.execute("library.toggleFilters", json!({}))?;
            filter_set_aside = toggled["enabled"] == Value::Bool(false);
        }
        client.execute("library.selectAll", json!({}))?;
        let state = client.execute("library.state", json!({}))?;
        let all = ids(&state["selection"]["ids"]);
        ensure_complete(all.len(), total)?;
        Ok::<_, anyhow::Error>(all)
    })();
    if filter_set_aside {
        client.execute("library.toggleFilters", json!({}))?;
    }
    restore_view(client, &before)?;
    result
}

/// A list of `listed` photo ids is the whole library of `total`.
fn ensure_complete(listed: usize, total: u64) -> Result<()> {
    if u64::try_from(listed).ok() != Some(total) {
        bail!(
            "listed {listed} of the library's {total} photos (a filter or view LightCraft keeps on?): \
             nothing was marked; clear the filter bar and run again"
        );
    }
    Ok(())
}

fn restore_view(client: &mut Client, before: &Value) -> Result<()> {
    let source = &before["source"];
    let mut params = json!({"kind": source["kind"].as_str().unwrap_or("all")});
    if let Some(id) = source.get("id").filter(|v| !v.is_null()) {
        params["id"] = id.clone();
    }
    if source["kind"].as_str() == Some("libraryFolder")
        && let Some(path) = before["libraryFolder"].as_str()
    {
        params["path"] = json!(path);
    }
    client.execute("library.source", params)?;
    let selected = ids(&before["selection"]["ids"]);
    if selected.is_empty() {
        client.execute("library.selectNone", json!({}))?;
    } else {
        let mut params = json!({"ids": selected});
        if let Some(active) = before["selection"]["active"].as_u64() {
            params["active"] = json!(active);
        }
        client.execute("library.select", params)?;
    }
    Ok(())
}

fn ids(value: &Value) -> Vec<u64> {
    value
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

fn array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>> {
    value
        .as_array()
        .with_context(|| format!("{what}: expected a list, got {}", short(value)))
}

fn short(value: &Value) -> String {
    let text = value.to_string();
    text.chars().take(200).collect()
}

/// Mark the plan in the library: an album folder `folder_name` holding one album per marked
/// category that has photos. Refused when an album or folder of that name is already at the
/// top level, so a second run never mixes with the first. → album ids by category.
pub fn apply(
    client: &mut Client,
    plan: &Plan,
    folder_name: &str,
) -> Result<BTreeMap<Category, u64>> {
    let albums = client.execute("albums.list", json!({}))?;
    if array(&albums, "albums.list")?
        .iter()
        .any(|a| a["name"].as_str() == Some(folder_name))
    {
        bail!(
            "an album or folder named {folder_name:?} already exists: remove it or choose another --album-folder"
        );
    }
    let folder = client.execute("album.create", json!({"name": folder_name, "folder": true}))?;
    let folder_id = folder["id"]
        .as_u64()
        .context("album.create: no folder id")?;
    let mut made = BTreeMap::new();
    for category in Category::MARKED {
        let Some(photos) = plan.photos.get(&category).filter(|p| !p.is_empty()) else {
            continue;
        };
        let album = client.execute(
            "album.create",
            json!({"name": category.album_name(), "parent": folder_id}),
        )?;
        let album_id = album["id"].as_u64().context("album.create: no album id")?;
        for chunk in photos.chunks(ADD_CHUNK) {
            client.execute("album.addPhotos", json!({"id": album_id, "ids": chunk}))?;
        }
        made.insert(category, album_id);
    }
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(id: i64, status: i64, path: &str) -> ImageLocation {
        ImageLocation {
            id,
            status,
            path: Some(PathBuf::from(path)),
            captured: None,
        }
    }
    fn photo(id: u64, path: &str, present: bool) -> LibraryPhoto {
        LibraryPhoto {
            id,
            path: path.to_string(),
            present,
        }
    }

    fn index() -> DigikamIndex {
        DigikamIndex::new(
            &[
                image(1, 1, "/P/2020/a.ORF"),
                image(2, 4, "/P/2020/b.jpg"),
                image(3, 3, "/P/2020/c.jpg"),
                image(4, 1, "/P/2020/gone.jpg"),
                image(5, 1, "/P/2020/Zu\u{0308}rich.jpg"),
            ],
            &[PathBuf::from("/P")],
        )
    }

    #[test]
    fn each_relation_to_digikam_gets_its_own_category() {
        let index = index();
        let cases = [
            (photo(1, "/P/2020/a.ORF", true), Category::Kept),
            (photo(2, "/P/2020/b.jpg", false), Category::DeletedInDigikam),
            (
                photo(3, "/P/2020/c.jpg", true),
                Category::RemovedInDigikamOnDisk,
            ),
            (
                photo(4, "/P/2020/gone.jpg", false),
                Category::GoneButActiveInDigikam,
            ),
            (
                photo(5, "/P/2020/new.jpg", true),
                Category::NotInDigikamOnDisk,
            ),
            (
                photo(6, "/P/2020/lost.jpg", false),
                Category::GoneNotInDigikam,
            ),
            (
                photo(7, "/Users/me/Pictures/x.jpg", true),
                Category::OutsideDigikamRoots,
            ),
        ];
        for (photo, want) in cases {
            assert_eq!(index.classify(&photo), want, "{}", photo.path);
        }
    }

    #[test]
    fn paths_match_across_letter_case_and_unicode_composition() {
        let index = index();
        assert_eq!(
            index.classify(&photo(1, "/p/2020/A.orf", true)),
            Category::Kept
        );
        // composed ü in the library, decomposed in digiKam
        assert_eq!(
            index.classify(&photo(2, "/P/2020/Z\u{00fc}rich.jpg", true)),
            Category::Kept
        );
    }

    #[test]
    fn a_root_matches_whole_folder_names_only() {
        let index = index();
        // `/P` must not cover `/Pictures`
        assert_eq!(
            index.classify(&photo(1, "/Pictures/a.jpg", true)),
            Category::OutsideDigikamRoots
        );
    }

    #[test]
    fn a_partial_photo_list_is_refused() {
        assert!(ensure_complete(174_322, 174_322).is_ok());
        let err = ensure_complete(1_048, 174_322).unwrap_err().to_string();
        assert!(err.contains("1048 of the library's 174322"), "{err}");
    }

    #[test]
    fn plan_groups_ids_and_keeps_examples_of_marked_photos_only() {
        let index = index();
        let photos = [
            photo(9, "/P/2020/a.ORF", true),
            photo(8, "/P/2020/lost.jpg", false),
            photo(7, "/P/2020/lost2.jpg", false),
        ];
        let plan = plan(&photos, &index);
        assert_eq!(plan.photos[&Category::GoneNotInDigikam], vec![7, 8]);
        assert_eq!(plan.photos[&Category::Kept], vec![9]);
        assert!(plan.examples.get(&Category::Kept).is_none_or(Vec::is_empty));
    }
}
