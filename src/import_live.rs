//! Add digiKam photos to the library open in a running LightCraft, through its control channel:
//! the photos captured since a date that the library doesn't have yet, with digiKam's database
//! metadata (the same mapping as `import`, [`crate::adapter::map`]) set by LightCraft's own
//! commands. The app imports each file itself (reading its EXIF and XMP sidecar); digiKam's
//! database values are then set on top, as `import` gives them precedence. Photos the library
//! already has are left alone.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use lightcraft_engine::catalog::{ColorLabel, Flag, Photo, PhotoId};
use serde::Serialize;
use serde_json::{Value, json};

use crate::adapter::{self, Options};
use crate::control::Client;
use crate::model::{Record, text};
use crate::source::Source;

/// Files per `library.import` (the app imports on its UI thread; small batches keep it responsive).
const IMPORT_BATCH: usize = 100;
/// Paths per `library.importPreview`.
const PREVIEW_BATCH: usize = 500;
const RAW_EXTENSIONS: &[&str] = &[
    "orf", "rw2", "dng", "cr2", "cr3", "nef", "nrw", "arw", "raf", "pef", "srw", "rwl", "raw",
];

/// What digiKam's database says about one photo, in LightCraft's terms.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Wanted {
    pub rating: u8,
    pub flag: Option<&'static str>,
    pub label: Option<&'static str>,
    pub keywords: Vec<String>,
    /// setMeta text fields that are not empty.
    pub text: BTreeMap<&'static str, String>,
    pub gps: Option<(f64, f64)>,
}

impl Wanted {
    pub fn from_photo(photo: &Photo) -> Self {
        let m = &photo.meta;
        let text = [
            ("title", &m.title),
            ("caption", &m.caption),
            ("copyright", &m.copyright),
            ("creator", &m.creator),
            ("location", &m.location),
            ("city", &m.city),
            ("state", &m.state),
            ("country", &m.country),
        ]
        .into_iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, v)| (k, v.clone()))
        .collect();
        Wanted {
            rating: photo.rating,
            flag: match photo.flag {
                Flag::Pick => Some("pick"),
                Flag::Reject => Some("reject"),
                Flag::None => None,
            },
            label: photo.label.map(|l| match l {
                ColorLabel::Red => "red",
                ColorLabel::Yellow => "yellow",
                ColorLabel::Green => "green",
                ColorLabel::Blue => "blue",
                ColorLabel::Purple => "purple",
            }),
            keywords: m.keywords.clone(),
            text,
            gps: m.gps,
        }
    }
}

/// A digiKam photo chosen for import.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub source_id: i64,
    pub path: String,
    pub group_leader: Option<i64>,
    pub wanted: Wanted,
}

/// Active digiKam images captured on or after `since` (`YYYY-MM-DD`, compared with the stored
/// capture date) whose file is on disk. With `skip_raw_companions`, a JPEG next to a raw of the
/// same name (a camera's RAW+JPEG pair) is left out, as a Lightroom catalog keeps only the raw.
pub fn candidates(
    source: &Source,
    since: &str,
    options: &Options,
    skip_raw_companions: bool,
) -> Result<(Vec<Candidate>, Vec<String>)> {
    let mut records: Vec<Record> = Vec::new();
    for index in source.active() {
        let record = source.record(index, false)?;
        let captured = text(record.row("ImageInformation"), "creationDate");
        if captured.is_empty() || captured.as_str() < since || !record.present {
            continue;
        }
        records.push(record);
    }
    let raws: HashSet<(String, String)> = records
        .iter()
        .filter(|r| has_extension(&r.path, RAW_EXTENSIONS))
        .filter_map(|r| stem_key(&r.path))
        .collect();
    let mut skipped = Vec::new();
    let mut chosen = Vec::new();
    for record in records {
        let path = record
            .path
            .to_str()
            .context("photo path is not UTF-8")?
            .to_string();
        if skip_raw_companions
            && has_extension(&record.path, &["jpg", "jpeg"])
            && stem_key(&record.path).is_some_and(|k| raws.contains(&k))
        {
            skipped.push(path);
            continue;
        }
        let (photo, _) = adapter::map(&record, PhotoId(0), "", options)?;
        chosen.push(Candidate {
            source_id: record.source_id,
            path,
            group_leader: record.group_leader,
            wanted: Wanted::from_photo(&photo),
        });
    }
    Ok((chosen, skipped))
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .is_some_and(|e| extensions.contains(&e.as_str()))
}

/// (folder, lower-case stem) of a file.
fn stem_key(path: &Path) -> Option<(String, String)> {
    Some((
        path.parent()?.to_string_lossy().to_string(),
        path.file_stem()?.to_string_lossy().to_lowercase(),
    ))
}

/// The commands that give the imported photos (`ids`: candidate path → photo id) digiKam's
/// values, grouped so photos sharing a value take one command, and (with `stacks`) digiKam's
/// groups as stacks (leader on top) where at least two of a group's photos are in the library.
/// Without `stacks` the photos stay side by side, as LightCraft's own import leaves a raw and
/// its JPEG.
pub fn metadata_commands(
    candidates: &[Candidate],
    ids: &HashMap<String, u64>,
    stacks: bool,
) -> Vec<(String, Value)> {
    let mut by_rating: BTreeMap<u8, Vec<u64>> = BTreeMap::new();
    let mut by_flag: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    let mut by_label: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    let mut by_meta: BTreeMap<String, (Value, Vec<u64>)> = BTreeMap::new();
    let mut by_gps: BTreeMap<String, ((f64, f64), Vec<u64>)> = BTreeMap::new();
    let mut groups: BTreeMap<i64, Vec<(bool, u64)>> = BTreeMap::new();
    let by_source: HashMap<i64, u64> = candidates
        .iter()
        .filter_map(|c| Some((c.source_id, *ids.get(&c.path)?)))
        .collect();
    for c in candidates {
        let Some(&id) = ids.get(&c.path) else {
            continue;
        };
        let w = &c.wanted;
        if w.rating > 0 {
            by_rating.entry(w.rating).or_default().push(id);
        }
        if let Some(flag) = w.flag {
            by_flag.entry(flag).or_default().push(id);
        }
        if let Some(label) = w.label {
            by_label.entry(label).or_default().push(id);
        }
        let mut meta = serde_json::Map::new();
        for (k, v) in &w.text {
            meta.insert((*k).to_string(), json!(v));
        }
        if !w.keywords.is_empty() {
            meta.insert("addKeywords".to_string(), json!(w.keywords));
        }
        if !meta.is_empty() {
            let meta = Value::Object(meta);
            by_meta
                .entry(meta.to_string())
                .or_insert_with(|| (meta, Vec::new()))
                .1
                .push(id);
        }
        if let Some(gps) = w.gps {
            by_gps
                .entry(format!("{:.7},{:.7}", gps.0, gps.1))
                .or_insert_with(|| (gps, Vec::new()))
                .1
                .push(id);
        }
        if let Some(leader) = c.group_leader.filter(|_| stacks) {
            groups.entry(leader).or_default().push((false, id));
        }
    }
    for (leader, members) in &mut groups {
        let Some(&top) = by_source.get(leader) else {
            continue;
        };
        match members.iter_mut().find(|(_, m)| *m == top) {
            Some(member) => member.0 = true,
            None => members.push((true, top)),
        }
    }
    let mut out = Vec::new();
    for (rating, ids) in by_rating {
        out.push((
            "photo.rate".to_string(),
            json!({"rating": rating, "ids": ids}),
        ));
    }
    for (flag, ids) in by_flag {
        out.push(("photo.flag".to_string(), json!({"flag": flag, "ids": ids})));
    }
    for (label, ids) in by_label {
        out.push((
            "photo.label".to_string(),
            json!({"label": label, "ids": ids}),
        ));
    }
    for (_, (mut meta, ids)) in by_meta {
        meta["ids"] = json!(ids);
        out.push(("photo.setMeta".to_string(), meta));
    }
    for (_, ((lat, lon), ids)) in by_gps {
        out.push((
            "photo.setGps".to_string(),
            json!({"ids": ids, "lat": lat, "lon": lon}),
        ));
    }
    for members in groups.values() {
        if members.len() < 2 {
            continue;
        }
        let ids: Vec<u64> = members.iter().map(|(_, id)| *id).collect();
        let mut params = json!({"ids": ids, "collapsed": true});
        if let Some((_, top)) = members.iter().find(|(leader, _)| *leader) {
            params["top"] = json!(top);
        }
        out.push(("stack.group".to_string(), params));
    }
    out
}

/// Photo id per path among `paths` that the library already has as that file
/// (`library.importPreview`, which imports nothing). Paths it doesn't list (types LightCraft
/// can't import, such as video clips) are in neither map: → (in library, importable and new).
pub fn preview(
    client: &mut Client,
    paths: &[String],
) -> Result<(HashMap<String, u64>, HashSet<String>)> {
    let mut existing = HashMap::new();
    let mut new = HashSet::new();
    for chunk in paths.chunks(PREVIEW_BATCH) {
        let result = client.execute("library.importPreview", json!({"paths": chunk}))?;
        for c in result["candidates"]
            .as_array()
            .context("library.importPreview: no candidates")?
        {
            let Some(path) = c["path"].as_str() else {
                continue;
            };
            match (c["duplicate"].as_str(), c["existing"].as_u64()) {
                (Some("path"), Some(id)) => {
                    existing.insert(path.to_string(), id);
                }
                (None, _) if c["error"].is_null() => {
                    new.insert(path.to_string());
                }
                _ => {}
            }
        }
    }
    Ok((existing, new))
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub candidates: usize,
    pub already_in_library: usize,
    pub raw_companions_skipped: usize,
    /// Files LightCraft can't import (video clips…) or can't read, with their paths.
    pub not_importable: Vec<String>,
    pub to_import: usize,
    pub imported: usize,
    pub import_failed: Vec<Value>,
    pub commands: BTreeMap<String, usize>,
    pub applied: bool,
}

pub fn run(
    client: &mut Client,
    candidates: &[Candidate],
    raw_companions_skipped: usize,
    stacks: bool,
    apply: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<Report> {
    let mut report = Report {
        candidates: candidates.len() + raw_companions_skipped,
        raw_companions_skipped,
        applied: apply,
        ..Default::default()
    };
    let paths: Vec<String> = candidates.iter().map(|c| c.path.clone()).collect();
    progress("checking which files the library already has");
    let (existing, new) = preview(client, &paths)?;
    report.already_in_library = existing.len();
    report.not_importable = paths
        .iter()
        .filter(|p| !existing.contains_key(*p) && !new.contains(*p))
        .cloned()
        .collect();
    let to_import: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| new.contains(&c.path))
        .collect();
    report.to_import = to_import.len();
    if !apply {
        let ids: HashMap<String, u64> = to_import
            .iter()
            .enumerate()
            .map(|(n, c)| (c.path.clone(), n as u64))
            .collect();
        let owned: Vec<Candidate> = to_import.iter().map(|c| (*c).clone()).collect();
        for (command, _) in metadata_commands(&owned, &ids, stacks) {
            *report.commands.entry(command).or_default() += 1;
        }
        return Ok(report);
    }
    let import_paths: Vec<String> = to_import.iter().map(|c| c.path.clone()).collect();
    for (n, chunk) in import_paths.chunks(IMPORT_BATCH).enumerate() {
        progress(&format!(
            "importing {} of {}",
            (n * IMPORT_BATCH + chunk.len()).min(import_paths.len()),
            import_paths.len()
        ));
        let result = client.execute("library.import", json!({"paths": chunk, "mode": "add"}))?;
        if let Some(failed) = result["failed"].as_array() {
            report.import_failed.extend(failed.iter().cloned());
        }
    }
    progress("looking up the imported photos");
    let (ids, _) = preview(client, &import_paths)?;
    report.imported = ids.len();
    let owned: Vec<Candidate> = to_import.iter().map(|c| (*c).clone()).collect();
    let commands = metadata_commands(&owned, &ids, stacks);
    for (n, (command, params)) in commands.iter().enumerate() {
        if n % 100 == 0 {
            progress(&format!(
                "setting digiKam's metadata: {n} of {} commands",
                commands.len()
            ));
        }
        client.execute(command, params.clone())?;
        *report.commands.entry(command.clone()).or_default() += 1;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(source_id: i64, path: &str, leader: Option<i64>, wanted: Wanted) -> Candidate {
        Candidate {
            source_id,
            path: path.to_string(),
            group_leader: leader,
            wanted,
        }
    }

    #[test]
    fn shared_values_take_one_command_each() {
        let rated = Wanted {
            rating: 3,
            flag: Some("pick"),
            label: Some("red"),
            ..Default::default()
        };
        let cands = [
            candidate(1, "/a.jpg", None, rated.clone()),
            candidate(2, "/b.jpg", None, rated),
            candidate(3, "/c.jpg", None, Wanted::default()),
        ];
        let ids = HashMap::from([
            ("/a.jpg".to_string(), 10),
            ("/b.jpg".to_string(), 11),
            ("/c.jpg".to_string(), 12),
        ]);
        let cmds = metadata_commands(&cands, &ids, true);
        let rate: Vec<_> = cmds.iter().filter(|(c, _)| c == "photo.rate").collect();
        assert_eq!(rate.len(), 1);
        assert_eq!(rate[0].1["ids"], json!([10, 11]));
        // a photo digiKam says nothing about gets no command
        assert!(
            cmds.iter()
                .all(|(_, p)| !p["ids"].as_array().is_some_and(|a| a.contains(&json!(12))))
        );
    }

    #[test]
    fn keywords_are_added_and_text_fields_set_only_when_given() {
        let mut text = BTreeMap::new();
        text.insert("title", "Harbour".to_string());
        let w = Wanted {
            keywords: vec!["Places|Italy".to_string()],
            text,
            ..Default::default()
        };
        let cmds = metadata_commands(
            &[candidate(1, "/a.jpg", None, w)],
            &HashMap::from([("/a.jpg".to_string(), 5)]),
            true,
        );
        let (_, meta) = cmds.iter().find(|(c, _)| c == "photo.setMeta").unwrap();
        assert_eq!(meta["addKeywords"], json!(["Places|Italy"]));
        assert_eq!(meta["title"], "Harbour");
        assert!(
            meta.get("caption").is_none(),
            "an empty field must not clear the photo's own"
        );
    }

    #[test]
    fn a_digikam_group_becomes_a_stack_with_its_leader_on_top() {
        let cands = [
            candidate(1, "/P1.ORF", None, Wanted::default()),
            candidate(2, "/P1.JPG", Some(1), Wanted::default()),
            candidate(3, "/lonely.JPG", Some(99), Wanted::default()),
        ];
        let ids = HashMap::from([
            ("/P1.ORF".to_string(), 20),
            ("/P1.JPG".to_string(), 21),
            ("/lonely.JPG".to_string(), 22),
        ]);
        let stacks: Vec<_> = metadata_commands(&cands, &ids, true)
            .into_iter()
            .filter(|(c, _)| c == "stack.group")
            .collect();
        assert_eq!(
            stacks.len(),
            1,
            "a group with one photo in the library is no stack"
        );
        assert_eq!(stacks[0].1["top"], 20);
        let mut members: Vec<u64> = stacks[0].1["ids"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        members.sort_unstable();
        assert_eq!(members, vec![20, 21]);
    }

    #[test]
    fn without_stacks_a_digikam_group_stays_side_by_side() {
        let cands = [
            candidate(1, "/P1.ORF", None, Wanted::default()),
            candidate(2, "/P1.JPG", Some(1), Wanted::default()),
        ];
        let ids = HashMap::from([("/P1.ORF".to_string(), 20), ("/P1.JPG".to_string(), 21)]);
        assert!(
            metadata_commands(&cands, &ids, false)
                .iter()
                .all(|(c, _)| c != "stack.group")
        );
        assert!(
            metadata_commands(&cands, &ids, true)
                .iter()
                .any(|(c, _)| c == "stack.group")
        );
    }

    #[test]
    fn photos_that_were_not_imported_get_no_commands() {
        let w = Wanted {
            rating: 5,
            ..Default::default()
        };
        let cmds = metadata_commands(&[candidate(1, "/a.mov", None, w)], &HashMap::new(), true);
        assert!(cmds.is_empty());
    }

    #[test]
    fn raw_companions_are_recognised_by_folder_and_stem() {
        assert_eq!(
            stem_key(Path::new("/x/P1.JPG")),
            stem_key(Path::new("/x/p1.orf"))
        );
        assert_ne!(
            stem_key(Path::new("/x/P1.JPG")),
            stem_key(Path::new("/y/P1.ORF"))
        );
        assert!(has_extension(Path::new("/x/P1.ORF"), RAW_EXTENSIONS));
    }
}
