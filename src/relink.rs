//! Point missing photos at the same relative path under a new folder (a drive mounted under
//! another name, a photo tree moved as a whole), through the running app's control channel.
//!
//! Only photos the app reports missing are considered, and only those whose file exists at the
//! new place are relinked; the app does it with its own Find Missing command, as one undo step.
//! Find Missing on its own matches by file name and size, which can't tell camera names like
//! `IMG_0001.JPG` apart and skips them; a path prefix keeps the folder structure instead.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use crate::control::Client;

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Found {
    pub id: u64,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub found: Vec<Found>,
    /// Missing photos under `from` with nothing at the new place.
    pub not_at_new_place: Vec<String>,
    /// Missing photos elsewhere (not under `from`).
    pub elsewhere: usize,
}

/// `from` with exactly one trailing `/`, so `/Volumes/Photos` doesn't cover `/Volumes/Photos Archive`.
fn folder(prefix: &str) -> String {
    format!("{}/", prefix.trim_end_matches('/'))
}

pub fn plan(
    missing: &[(u64, String)],
    from: &str,
    to: &str,
    exists: &dyn Fn(&str) -> bool,
) -> Plan {
    let (from, to) = (folder(from), folder(to));
    let mut plan = Plan::default();
    for (id, path) in missing {
        let Some(rest) = path.strip_prefix(&from) else {
            plan.elsewhere += 1;
            continue;
        };
        let target = format!("{to}{rest}");
        if exists(&target) {
            plan.found.push(Found {
                id: *id,
                from: path.clone(),
                to: target,
            });
        } else {
            plan.not_at_new_place.push(path.clone());
        }
    }
    plan
}

pub fn missing(client: &mut Client) -> Result<Vec<(u64, String)>> {
    let list = client.execute("library.missing", json!({}))?;
    Ok(list
        .as_array()
        .context("library.missing: expected a list")?
        .iter()
        .filter_map(|m| Some((m["id"].as_u64()?, m["path"].as_str()?.to_string())))
        .collect())
}

/// Relink the plan's photos in one step (`library.findMissing` given what was found). → the
/// app's answer: `{found, missing, ambiguous}`.
pub fn apply(client: &mut Client, plan: &Plan) -> Result<Value> {
    let found: Vec<Value> = plan
        .found
        .iter()
        .map(|f| json!({"id": f.id, "from": f.from, "to": f.to, "by": "name"}))
        .collect();
    client.execute(
        "library.findMissing",
        json!({"found": found, "missing": plan.not_at_new_place.len(), "ambiguous": []}),
    )
}

/// Both prefixes are absolute folders, and the new one is on this computer now.
pub fn check_prefixes(from: &str, to: &str) -> Result<()> {
    ensure!(
        from.starts_with('/') && to.starts_with('/'),
        "--from and --to must be absolute folder paths"
    );
    ensure!(
        folder(from) != folder(to),
        "--from and --to are the same folder"
    );
    ensure!(
        Path::new(to).is_dir(),
        "{to}: not a folder on this computer"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photos_move_to_the_same_relative_path_when_their_file_is_there() {
        let missing = vec![
            (1, "/Volumes/Photos/Pictures/2020/a.ORF".to_string()),
            (2, "/Volumes/Photos/Pictures/2020/gone.jpg".to_string()),
            (3, "/Users/me/elsewhere.jpg".to_string()),
        ];
        let on_disk = ["/Volumes/Photos Archive/Pictures/2020/a.ORF"];
        let plan = plan(
            &missing,
            "/Volumes/Photos/Pictures",
            "/Volumes/Photos Archive/Pictures/",
            &|p| on_disk.contains(&p),
        );
        assert_eq!(
            plan.found,
            vec![Found {
                id: 1,
                from: missing[0].1.clone(),
                to: on_disk[0].to_string(),
            }]
        );
        assert_eq!(plan.not_at_new_place, vec![missing[1].1.clone()]);
        assert_eq!(plan.elsewhere, 1);
    }

    #[test]
    fn a_prefix_covers_whole_folder_names_only() {
        let missing = vec![(1, "/Volumes/Photos Archive/a.jpg".to_string())];
        let plan = plan(&missing, "/Volumes/Photos", "/Volumes/New", &|_| true);
        assert!(
            plan.found.is_empty(),
            "/Volumes/Photos must not cover /Volumes/Photos Archive"
        );
        assert_eq!(plan.elsewhere, 1);
    }

    #[test]
    fn prefixes_must_be_distinct_absolute_folders() {
        assert!(check_prefixes("relative", "/").is_err());
        assert!(check_prefixes("/tmp", "/tmp/").is_err());
        assert!(check_prefixes("/Volumes/old-name", "/").is_ok());
    }
}
