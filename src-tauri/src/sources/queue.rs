//! Durable Downloader state. A transfer is recorded as paused before spawning
//! the child so even a hard shutdown leaves a resumable, never auto-run row.
use super::{validate_media_url, video::format_selector, MAX_METADATA_TITLE_BYTES};
use crate::durable;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum Action {
    Load,
    Add {
        entries: Vec<super::video::Entry>,
        quality: String,
    },
    Remove {
        id: String,
    },
    Retry {
        id: String,
    },
    ClearDone,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    folder: Option<String>,
    items: Vec<Item>,
}

#[derive(Serialize)]
struct Item {
    id: String,
    url: String,
    title: String,
    quality: String,
    status: String,
    path: Option<String>,
    bytes: u64,
}

fn db_error(e: rusqlite::Error) -> String {
    format!("Gagal mengakses antrean unduhan: {e}")
}

pub(super) fn parts_dir(root: &Path, id: &str) -> Result<PathBuf, String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("ID antrean tidak valid.".into());
    }
    let base = root.join("download-parts");
    durable::create_private_dir_all(&base)
        .map_err(|e| format!("Gagal menyiapkan cache unduhan: {e}"))?;
    Ok(base.join(id))
}

pub(super) fn prepare(dir: &Path) -> Result<(), String> {
    durable::create_private_dir_all(dir)
        .map_err(|e| format!("Folder unduhan parsial tidak valid: {e}"))?;
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !meta.is_file() || durable::is_link(&meta) {
            return Err("Cache unduhan berisi entri yang tidak aman.".into());
        }
    }
    Ok(())
}

pub(super) fn discard(root: &Path, id: &str) -> Result<(), String> {
    let dir = parts_dir(root, id)?;
    match durable::require_plain_directory(&dir) {
        Ok(()) => {
            fs::remove_dir_all(dir).map_err(|e| format!("Gagal membersihkan cache unduhan: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Folder cache tidak valid: {e}")),
    }
}

pub(crate) fn set_folder(conn: &Connection, folder: &str) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO download_destination (id,folder) VALUES(1,?1)",
        [folder],
    )
    .map_err(db_error)?;
    Ok(())
}

fn folder(conn: &Connection) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT folder FROM download_destination WHERE id=1",
        [],
        |r| r.get(0),
    )
    .optional()
    .map_err(db_error)
}

pub(crate) fn apply(
    conn: &mut Connection,
    root: &Path,
    action: Action,
) -> Result<Snapshot, String> {
    let tx = conn.transaction().map_err(db_error)?;
    match action {
        Action::Load => {}
        Action::Add { entries, quality } => {
            format_selector(&quality)?;
            if entries.len() > 100 {
                return Err("Maksimal 100 entri per penambahan.".into());
            }
            for entry in entries {
                validate_media_url(&entry.url)?;
                if entry.title.len() > MAX_METADATA_TITLE_BYTES {
                    return Err("Judul terlalu panjang.".into());
                }
                tx.execute(
                    "INSERT INTO download_queue (id,url,title,quality)
                    SELECT ?1,?2,?3,?4 WHERE NOT EXISTS (
                    SELECT 1 FROM download_queue WHERE url=?2 AND quality=?4 AND status!='done')",
                    params![
                        uuid::Uuid::new_v4().simple().to_string(),
                        entry.url,
                        entry.title,
                        quality
                    ],
                )
                .map_err(db_error)?;
            }
        }
        Action::Remove { id } => {
            if tx
                .execute("DELETE FROM download_queue WHERE id=?1", [&id])
                .map_err(db_error)?
                != 0
            {
                discard(root, &id)?;
            }
        }
        Action::ClearDone => {
            tx.execute("DELETE FROM download_queue WHERE status='done'", [])
                .map_err(db_error)?;
        }
        Action::Retry { id } => {
            tx.execute(
                "UPDATE download_queue SET status='waiting' WHERE id=?1 AND status='failed'",
                [id],
            )
            .map_err(db_error)?;
        }
    }
    let mut items = tx
        .prepare("SELECT id,url,title,quality,status,path,
            CASE WHEN status='done' THEN (SELECT bytes FROM downloads WHERE path=download_queue.path ORDER BY id DESC LIMIT 1) END
            FROM download_queue ORDER BY position")
        .map_err(db_error)?
        .query_map([], |r| {
            Ok(Item {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                quality: r.get(3)?,
                status: r.get(4)?,
                path: r.get(5)?,
                bytes: r.get::<_, Option<i64>>(6)?.unwrap_or_default().max(0) as u64,
            })
        })
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    // Removable drives can disappear between launches. Ask for a folder
    // again, preserving all partial files in app storage.
    let folder = folder(&tx)?.filter(|p| Path::new(p).is_absolute() && Path::new(p).is_dir());
    tx.commit().map_err(db_error)?;
    for item in &mut items {
        if matches!(item.status.as_str(), "paused" | "failed") {
            let path = parts_dir(root, &item.id)?;
            match durable::require_plain_directory(&path) {
                Ok(()) => item.bytes = crate::history::storage_tree_bytes(&path)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Cache unduhan tidak valid: {e}")),
            }
        }
    }
    Ok(Snapshot { folder, items })
}

pub(super) fn begin(
    conn: &Connection,
    id: &str,
    url: &str,
    title: &str,
    quality: &str,
    destination: &str,
) -> Result<Option<String>, String> {
    if folder(conn)?.as_deref() != Some(destination) || !Path::new(destination).is_absolute() {
        return Err("Pilih ulang folder unduhan.".into());
    }
    conn.query_row(
        "UPDATE download_queue SET status='paused'
        WHERE id=?1 AND url=?2 AND title=?3 AND quality=?4 AND status IN ('waiting','paused')
        RETURNING source_name",
        params![id, url, title, quality],
        |r| r.get(0),
    )
    .map_err(db_error)
}

pub(super) fn source_ready(conn: &Connection, id: &str, name: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE download_queue SET source_name=?2 WHERE id=?1",
        params![id, name],
    )
    .map_err(db_error)?;
    Ok(())
}

pub(super) fn failed(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE download_queue SET status='failed' WHERE id=?1 AND status='paused'",
        [id],
    )
    .map_err(db_error)?;
    Ok(())
}

pub(super) fn finish(conn: &Connection, id: &str, path: &str) -> Result<(), String> {
    let updated = conn.execute(
        "UPDATE download_queue SET status='done',path=?2,source_name=NULL WHERE id=?1 AND status='paused'",
        params![id,path],
    ).map_err(db_error)?;
    if updated != 1 {
        return Err("Entri antrean berubah sebelum penyimpanan.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::video::Entry;
    use super::*;

    fn add() -> Action {
        Action::Add {
            entries: vec![
                Entry {
                    title: "Ocean".into(),
                    url: "https://vimeo.com/1".into(),
                },
                Entry {
                    title: "Forest".into(),
                    url: "https://vimeo.com/2".into(),
                },
            ],
            quality: "720".into(),
        }
    }

    #[test]
    fn interrupted_queue_survives_reopen_and_rejects_cross_item_resume() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = root.join("queue.sqlite");
        let destination = root.to_str().unwrap();
        let mut conn = Connection::open(&db).unwrap();
        crate::history::initialize_schema(&conn).unwrap();
        set_folder(&conn, destination).unwrap();
        let snapshot = apply(&mut conn, root, add()).unwrap();
        let id = &snapshot.items[0].id;
        assert!(begin(
            &conn,
            id,
            "https://vimeo.com/2",
            "Ocean",
            "720",
            destination
        )
        .is_err());
        assert!(begin(
            &conn,
            id,
            "https://vimeo.com/1",
            "Ocean",
            "360",
            destination
        )
        .is_err());
        assert!(begin(&conn, id, "https://vimeo.com/1", "Ocean", "720", "../other").is_err());
        begin(
            &conn,
            id,
            "https://vimeo.com/1",
            "Ocean",
            "720",
            destination,
        )
        .unwrap();
        let parts = parts_dir(root, id).unwrap();
        prepare(&parts).unwrap();
        fs::write(parts.join("source.mp4.part"), b"partial").unwrap();
        fs::write(parts.join("source.mp4.ytdl"), b"cursor").unwrap();
        drop(conn);
        let mut conn = Connection::open(db).unwrap();
        crate::history::initialize_schema(&conn).unwrap();
        let restored = apply(&mut conn, root, Action::Load).unwrap();
        assert_eq!(restored.folder.as_deref(), Some(destination));
        assert_eq!(restored.items.len(), 2);
        assert_eq!(restored.items[0].id, *id);
        assert_eq!(restored.items[0].status, "paused");
        assert_eq!(restored.items[0].bytes, 13);
        assert_eq!(restored.items[1].status, "waiting");
        prepare(&parts).unwrap();
        assert_eq!(fs::read(parts.join("source.mp4.part")).unwrap(), b"partial");
        source_ready(&conn, id, "source.mp4").unwrap();
        failed(&conn, id).unwrap();
        apply(&mut conn, root, Action::Retry { id: id.clone() }).unwrap();
        assert_eq!(
            begin(
                &conn,
                id,
                "https://vimeo.com/1",
                "Ocean",
                "720",
                destination
            )
            .unwrap()
            .as_deref(),
            Some("source.mp4")
        );
        finish(&conn, id, "movie.mp4").unwrap();
        assert!(begin(
            &conn,
            id,
            "https://vimeo.com/1",
            "Ocean",
            "720",
            destination
        )
        .is_err());
        discard(root, id).unwrap();
        let kept = apply(&mut conn, root, Action::ClearDone).unwrap();
        assert_eq!(kept.items.len(), 1);
        assert_eq!(kept.items[0].title, "Forest");
    }

    #[test]
    fn removing_one_item_cleans_only_its_parts_and_invalid_additions_roll_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut conn = Connection::open_in_memory().unwrap();
        crate::history::initialize_schema(&conn).unwrap();
        let mut invalid = add();
        if let Action::Add { entries, .. } = &mut invalid {
            entries[1].url = "https://example.test/".into();
        }
        assert!(apply(&mut conn, root, invalid).is_err());
        assert!(apply(&mut conn, root, Action::Load)
            .unwrap()
            .items
            .is_empty());
        apply(&mut conn, root, add()).unwrap();
        let items = apply(&mut conn, root, add()).unwrap().items;
        assert_eq!(items.len(), 2);
        for item in &items {
            let dir = parts_dir(root, &item.id).unwrap();
            prepare(&dir).unwrap();
            fs::write(dir.join("source.part"), b"data").unwrap();
        }
        assert!(discard(root, "../../outside").is_err());
        apply(
            &mut conn,
            root,
            Action::Remove {
                id: items[0].id.clone(),
            },
        )
        .unwrap();
        assert!(!parts_dir(root, &items[0].id).unwrap().exists());
        assert!(parts_dir(root, &items[1].id)
            .unwrap()
            .join("source.part")
            .exists());
    }
}
