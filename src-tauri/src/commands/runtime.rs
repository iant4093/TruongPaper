//! Lightweight native runtime measurements for the Studio's RAM meter.
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeMemoryUsage {
    pub resident_bytes: u64,
}

#[tauri::command]
pub async fn runtime_get_memory_usage() -> Result<RuntimeMemoryUsage, String> {
    // Async + blocking pool: the Windows implementation enumerates every process, which must
    // not run on the main thread (the frontend polls this every few seconds).
    let resident_bytes =
        tokio::task::spawn_blocking(truongpaper_platform::memory::resident_memory_bytes)
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
    Ok(RuntimeMemoryUsage { resident_bytes })
}
