//! Lightweight native runtime measurements for the Studio's RAM meter.
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeMemoryUsage {
    pub resident_bytes: u64,
}

/// Async so the process snapshot (taken every few seconds while Studio is open) stays off the
/// main thread.
#[tauri::command]
pub async fn runtime_get_memory_usage() -> Result<RuntimeMemoryUsage, String> {
    tokio::task::spawn_blocking(truongpaper_platform::memory::resident_memory_bytes)
        .await
        .map_err(|err| err.to_string())?
        .map(|resident_bytes| RuntimeMemoryUsage { resident_bytes })
        .map_err(|err| err.to_string())
}
