//! Stage 1 of a Lightroom + digiKam migration: LightCraft's own Lightroom catalog import into a
//! new library, started through the running app's control channel (`file.importLightroom`)
//! and followed until it ends. LightCraft reads the catalog (or a Lightroom backup `.zip`)
//! itself; this only asks for it and waits.
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

use crate::control::Client;

/// How often the import's status is asked.
const POLL: Duration = Duration::from_secs(5);
/// Longest wait for the app to finish (a catalog of a few hundred thousand photos takes minutes).
const LIMIT: Duration = Duration::from_secs(6 * 3600);

/// Create the library `name` in folder `location`, open it and import `catalog` into it.
/// → the app's result of the import (photos added, missing originals, warnings…).
pub fn import_into_new_library(
    client: &mut Client,
    catalog: &Path,
    name: &str,
    location: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<Value> {
    ensure!(
        catalog.is_file(),
        "{}: no Lightroom catalog or backup here",
        catalog.display()
    );
    ensure!(
        location.is_absolute(),
        "--location must be a full folder path"
    );
    ensure!(!name.trim().is_empty(), "--name is empty");
    if location.join(name).exists() {
        bail!(
            "{} already exists: choose another --name (a new library needs a new folder)",
            location.join(name).display()
        );
    }
    let before = status(client)?;
    ensure!(
        before["running"] != Value::Bool(true),
        "a Lightroom import is already running in LightCraft"
    );
    let started = client.execute(
        "file.importLightroom",
        json!({"path": catalog, "into": "new", "name": name, "location": location}),
    )?;
    progress(&format!("started: {started}"));
    let t0 = Instant::now();
    loop {
        std::thread::sleep(POLL);
        let now = status(client)?;
        if now["running"] == Value::Bool(true) {
            progress(&format!(
                "{} {} of {}",
                now["step"].as_str().unwrap_or("importing"),
                now["done"],
                now["total"]
            ));
        } else if now != before && !now.is_null() {
            return Ok(now);
        }
        if t0.elapsed() > LIMIT {
            bail!(
                "the Lightroom import has not finished after {} hours",
                LIMIT.as_secs() / 3600
            );
        }
    }
}

/// The running import's progress, else the last result of this app session (`null` before any).
fn status(client: &mut Client) -> Result<Value> {
    client.execute("library.importLightroom", json!({"status": true}))
}
