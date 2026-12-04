# Lightroom catalog + digiKam → one LightCraft library

This is for someone who used Lightroom Classic for years, moved to digiKam at some point, and now wants a single LightCraft library:

- the Lightroom years come from the **Lightroom catalog**, with Lightroom's ratings, flags, keywords, collections and develop settings;
- **deletions made later in digiKam** are reflected, so photos removed there don't come back;
- the photos taken **since the Lightroom catalog ends** come from **digiKam**, with digiKam's ratings, labels, keywords and GPS.

Four stages do this, each a command of this tool. `scripts/lightroom-digikam-migration.sh` runs them in order.

All four work through the **running LightCraft app's control channel**: the app makes every change with its own commands, shows it, and can undo it (Edit ▸ Undo). Nothing is written to the Lightroom catalog, the digiKam database, the photo files or their XMP sidecars, and the commands don't depend on LightCraft's catalog file format.

## Before you start

- Build this tool: `cargo build --release --locked`.
- Start LightCraft with its control channel: `lightcraft --control 7980` (the default address the commands use is `127.0.0.1:7980`).
- Quit Lightroom and digiKam. The script copies digiKam's database into `work/` and reads the copy; digiKam must not be writing to it.
- Copy `scripts/migration.env.example` to `work/migration.env` (ignored by git) and fill in your paths.

```sh
scripts/lightroom-digikam-migration.sh --config work/migration.env
scripts/lightroom-digikam-migration.sh --config work/migration.env --from-stage 3   # resume
scripts/lightroom-digikam-migration.sh --config work/migration.env --only 2         # one stage
```

Each stage that changes the library first runs as a dry run, prints what it would do and asks. Reports (JSON) go to `work/migration-<date-time>/`.

## Stage 1: import the Lightroom catalog — `import-lightroom`

```sh
digikam2lightcraft import-lightroom --catalog "…/Lightroom Catalog.lrcat" --name "LightCraft Library" --location /Volumes/Work
```

LightCraft creates the library `--location/--name`, opens it, and imports the catalog with its own Lightroom importer (the same as File ▸ Import Lightroom Catalog… ▸ Create a new library). A **Lightroom backup `.zip`** from the catalog's `Backups` folder works as well. The command waits for the import to end and prints LightCraft's result.

What LightCraft carries over and what it doesn't is described in LightCraft's `docs/lightroom-catalog-import.md`. Worth knowing here:

- Originals are referenced where the catalog says they are; nothing is copied.
- Lightroom treats a RAW+JPEG pair as one photo (the JPEG is a "sidecar"), so only the raw is imported.
- Video clips in the catalog come in as video entries (no thumbnail or playback yet in LightCraft).

## Stage 2: relink a renamed drive — `relink-prefix`

```sh
digikam2lightcraft relink-prefix --from "/Volumes/OldName/Photos" --to "/Volumes/NewName/Photos"          # report
digikam2lightcraft relink-prefix --from "/Volumes/OldName/Photos" --to "/Volumes/NewName/Photos" --apply  # relink
```

A catalog records absolute paths. If the photo drive is mounted under another name now (or the photo folder moved as a whole), every photo shows as missing. This stage takes LightCraft's list of missing photos and points each one at the **same relative path under the new folder** — only where that file exists — in one undoable step.

LightCraft's own File ▸ Find Missing Photos is not enough for a whole drive: it matches by file name and size, and a Lightroom catalog records no sizes, so the many photos that share a camera file name (`IMG_0001.JPG`, `DSC00292.JPG`) are ambiguous and left alone. Photos whose file isn't at the new place either stay missing and are listed; stage 3 deals with them.

## Stage 3: reconcile with digiKam — `reconcile`

```sh
digikam2lightcraft reconcile --database work/…/digikam4.db --root "1=/Volumes/NewName/Photos"          # report
digikam2lightcraft reconcile --database work/…/digikam4.db --root "1=/Volumes/NewName/Photos" --apply  # mark
```

Photos deleted in digiKam after the Lightroom catalog was last saved are still in the catalog. This stage compares every photo of the library with digiKam's database and sorts it:

| Album | Meaning |
|---|---|
| (none) | digiKam has the file as an active photo: kept |
| File gone, never in digiKam | the file is gone and digiKam has no record of it — usually deleted in digiKam |
| Deleted in digiKam (file gone) | the file is gone and digiKam's record of it is trashed or removed |
| File gone, digiKam still lists it | digiKam's database is behind the disk |
| Removed in digiKam, file still on disk | digiKam removed it, but the file is still there |
| Not in digiKam, file on disk | digiKam never catalogued the file |
| Outside digiKam's folders | not under any `--root`: digiKam can't say |

With `--apply`, the photos of each category go into an album of that name inside the album folder `--album-folder` (default "digiKam reconcile"). **Nothing is removed**: review the albums, select what should go and choose Delete (photos move to Recently Deleted; files on disk are never touched), then delete the album folder. digiKam forgets the folder of a photo it removes, so "deleted in digiKam" mostly shows up as "File gone, never in digiKam".

`--root ID=/folder` maps digiKam's album root ids (table `AlbumRoots`; `digikam2lightcraft inspect` lists them) to folders on this computer, repeatable. Paths are compared ignoring letter case and Unicode composition, as macOS volumes do.

How LightCraft's photo list is read: `library.missing` for the missing ones, then a `library.importPreview` per folder under the roots (it reports, for each file, the library photo that already has it, and imports nothing), then `photo.inspect` for the rest (virtual copies, video clips). To list every photo id the command briefly switches the view to All Photographs, sets an active filter aside and selects everything; the view, filter and selection are put back afterwards. If it can't see every photo, it stops without marking anything.

## Stage 4: add the digiKam photos — `import-new`

```sh
digikam2lightcraft import-new --database work/…/digikam4.db --root "1=/Volumes/NewName/Photos" --since 2026-05-01 --no-stacks          # report
digikam2lightcraft import-new --database work/…/digikam4.db --root "1=/Volumes/NewName/Photos" --since 2026-05-01 --no-stacks --apply  # import
```

Imports the active digiKam photos **captured on or after `--since`** that the library doesn't have yet, then gives them digiKam's database values with LightCraft's commands: rating, pick/reject, colour label, keywords (added), title, caption, copyright, creator, location fields and GPS. LightCraft reads each file's EXIF and XMP sidecar on import; digiKam's database values are set on top (the same precedence as `import`). Photos the library already has are skipped, so running it again adds only what's new.

- Choose `--since` where the Lightroom catalog ends. Check the last month the catalog really covers: a catalog saved in June may stop in April.
- **RAW+JPEG pairs.** LightCraft's own import keeps a raw and its JPEG as two photos side by side. `--no-stacks` does the same; without it, digiKam's groups become collapsed stacks. `--skip-raw-companions` leaves the JPEG out instead, as Lightroom does.
- A photo with no capture date in the file gets the file's date from digiKam, so an old scan saved recently can count as "since".
- **Video clips** (`.mov`, `.mp4`…) are listed as not importable: LightCraft's file import doesn't take video yet. Faces named in digiKam aren't transferred by this command.

## Undo and repeat

Every change is one or more ordinary undo steps in LightCraft. The commands only read what they compare, so each can run again: stage 2 finds nothing left to relink, stage 3 refuses to reuse an existing album folder name, stage 4 skips photos the library has. The older `extract` / `import` workflow in [README.md](README.md) remains for building a separate digiKam-only library with replayable identities.
