//! Commands for the ER diagram and the schema designer.

use crate::db::schema::{self, ApplyRequest, ApplyResult, Plan, SchemaModel};
use crate::db::Sessions;
use base64::Engine as _;
use tauri::State;

/// A database's tables, columns, keys and indexes (MongoDB: collections with sampled fields).
#[tauri::command]
pub async fn schema_load(sessions: State<'_, Sessions>, session_id: String, database: String) -> Result<SchemaModel, String> {
    let session = sessions.get(&session_id).await?;
    schema::load(&session, &database).await
}

/// The DDL that turns the loaded schema into the designed one, with warnings and refusals.
#[tauri::command]
pub async fn schema_plan(
    sessions: State<'_, Sessions>,
    session_id: String,
    database: String,
    before: SchemaModel,
    after: SchemaModel,
) -> Result<Plan, String> {
    let session = sessions.get(&session_id).await?;
    let dialect = schema::dialect_of(&session).ok_or("The schema designer isn't available for MongoDB.")?;
    Ok(schema::plan(dialect, &database, &before, &after))
}

/// Run the confirmed statements in order, stopping at the first error. Refused (nothing run)
/// when the database's structure is no longer the `before` the plan was made from.
#[tauri::command]
pub async fn schema_apply(
    sessions: State<'_, Sessions>,
    session_id: String,
    database: String,
    before: SchemaModel,
    after: SchemaModel,
    statements: Vec<String>,
) -> Result<ApplyResult, String> {
    let session = sessions.get(&session_id).await?;
    schema::apply(&session, ApplyRequest { database, before, after, statements }).await
}

/// Save an exported diagram: `text` (SVG) or `base64` (PNG) to a path the user chose.
#[tauri::command]
pub async fn schema_save_file(path: String, text: Option<String>, base64: Option<String>) -> Result<(), String> {
    let bytes = match (text, base64) {
        (Some(t), _) => t.into_bytes(),
        (None, Some(b)) => base64::engine::general_purpose::STANDARD.decode(b).map_err(|e| e.to_string())?,
        (None, None) => return Err("Nothing to save.".into()),
    };
    tokio::task::spawn_blocking(move || std::fs::write(&path, bytes).map_err(|e| format!("Could not save {path}: {e}")))
        .await
        .map_err(|e| e.to_string())?
}
