//! The computer's networks, for Settings › Connection › Networks.

use prism_core::manager::Core;
use prism_core::networks::NetworkInfo;
use tauri::State;

use crate::commands::CmdResult;

#[tauri::command]
pub async fn list_networks(core: State<'_, Core>) -> CmdResult<Vec<NetworkInfo>> {
    core.networks().await.map_err(|e| format!("{e:#}"))
}
