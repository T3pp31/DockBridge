use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::store::{app_data_dir, atomic_write_secure, read_secure_file, DataError};

#[derive(Debug, Clone)]
pub struct PathBookmarkData {
    pub id: Uuid,
    pub pane: BookmarkPane,
    pub profile_id: Option<Uuid>,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BookmarkPane {
    Local,
    Remote,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredBookmark {
    id: Uuid,
    pane: BookmarkPane,
    profile_id: Option<Uuid>,
    name: String,
    path: String,
}

fn bookmarks_path() -> Result<PathBuf, DataError> {
    Ok(app_data_dir()?.join("bookmarks.json"))
}

pub fn load_bookmarks() -> Result<Vec<PathBookmarkData>, DataError> {
    let path = bookmarks_path()?;
    let Some(bytes) = read_secure_file(&path)? else {
        return Ok(Vec::new());
    };
    let stored: Vec<StoredBookmark> = serde_json::from_slice(&bytes)
        .map_err(|error| DataError::InvalidData(format!("bookmarks cannot be decoded: {error}")))?;
    Ok(stored
        .into_iter()
        .map(|bookmark| PathBookmarkData {
            id: bookmark.id,
            pane: bookmark.pane,
            profile_id: bookmark.profile_id,
            name: bookmark.name,
            path: bookmark.path,
        })
        .collect())
}

pub fn save_bookmarks(bookmarks: &[PathBookmarkData]) -> Result<(), DataError> {
    let stored: Vec<StoredBookmark> = bookmarks
        .iter()
        .map(|bookmark| StoredBookmark {
            id: bookmark.id,
            pane: bookmark.pane,
            profile_id: bookmark.profile_id,
            name: bookmark.name.clone(),
            path: bookmark.path.clone(),
        })
        .collect();
    let bytes = serde_json::to_vec_pretty(&stored)
        .map_err(|error| DataError::InvalidData(error.to_string()))?;
    atomic_write_secure(&bookmarks_path()?, &bytes)
}
