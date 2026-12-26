//! The commands the interface sends, as in the app's shell (`app/src-tauri/src/commands.rs`), for
//! everything that works without a desktop. What is about windows is done in `web/bridge.js`.

use std::fmt::Display;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use prism_core::events::{BatchEntry, CaptureSource, SniffedStream};
use prism_core::manager::{NewItem, StartMode};
use prism_core::model::{ItemKind, now_ms};
use prism_torrent::TorrentSource;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::{Failure, Server, Shared};

/// A command's arguments by name. One that is missing counts as `null`.
struct Args(Map<String, Value>);

impl Args {
    fn get<T: DeserializeOwned>(&mut self, name: &str) -> Result<T, Failure> {
        let value = self.0.remove(name).unwrap_or(Value::Null);
        serde_json::from_value(value).map_err(|e| Failure::bad(format!("{name}: {e}")))
    }

    /// The fields of an argument that is an object.
    fn fields(&mut self, name: &str) -> Result<Args, Failure> {
        self.get(name).map(Args)
    }

    fn text(&mut self, name: &str) -> Result<Option<String>, Failure> {
        let text: Option<String> = self.get(name)?;
        Ok(text.filter(|t| !t.trim().is_empty()))
    }
}

pub async fn invoke(
    State(s): Shared,
    Path(command): Path<String>,
    Json(args): Json<Map<String, Value>>,
) -> Response {
    match command.as_str() {
        "read_sound_file" => sound(&s, Args(args)).into_response(),
        "export_list" => attachment(s.core.export_list()),
        "export_settings" => attachment(s.core.export_settings()),
        "export_diagnostics" => attachment(diagnostics(&s)),
        _ => match run(&s, &command, Args(args)).await {
            Ok(value) => Json(value).into_response(),
            Err(e) => {
                tracing::debug!("{command}: {}", e.1);
                e.into_response()
            }
        },
    }
}

fn attachment(made: anyhow::Result<impl Into<Vec<u8>>>) -> Response {
    let kind = [(header::CONTENT_TYPE, "application/octet-stream")];
    match made {
        Ok(bytes) => (kind, bytes.into()).into_response(),
        Err(e) => Failure::bad(e).into_response(),
    }
}

fn diagnostics(s: &Server) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("diagnostics.zip");
    s.core.export_diagnostics(&path)?;
    Ok(std::fs::read(path)?)
}

/// A sound chosen in Settings › Sounds, for the browser to play.
fn sound(s: &Server, mut args: Args) -> Result<Response, Failure> {
    let path: String = args.get("path")?;
    let extension = FsPath::new(&path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !s.core.settings().sounds.is_custom_file(&path)
        || !prism_core::settings::SOUND_FILE_EXTENSIONS.contains(&extension.as_str())
    {
        return Err(Failure::bad("not a chosen sound file"));
    }
    let size = std::fs::metadata(&path).map_err(Failure::bad)?.len();
    if size > 8 * 1024 * 1024 {
        return Err(Failure::bad("the sound file is too large"));
    }
    Ok(attachment(std::fs::read(&path).map_err(Into::into)))
}

fn json(value: impl Serialize) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(Failure::bad)
}

/// Some errors are codes the interface explains, so the text is what the app sends.
fn tried<E: Display>(result: Result<impl Serialize, E>) -> Result<Value, Failure> {
    result.map_err(Failure::bad).and_then(json)
}

/// With the causes, for the commands where the app adds them.
fn detailed(result: anyhow::Result<impl Serialize>) -> Result<Value, Failure> {
    tried(result.map_err(|e| format!("{e:#}")))
}

const NOT_AN_ADDRESS: &str = "The address must start with http://, https://, ftp:// or magnet:";

// Commands without an answer give `()`, which is the `null` the interface expects.
#[allow(clippy::unit_arg)]
async fn run(s: &Arc<Server>, command: &str, mut a: Args) -> Result<Value, Failure> {
    let core = s.core.clone();
    match command {
        "bootstrap" => json(core.bootstrap()),
        "update_settings" => tried(core.update_settings(&a.get::<Value>("patch")?)),
        "toggle_speed_limiter" => tried(core.toggle_speed_limiter()),

        // ----- adding downloads
        "add_url" => {
            let mut a = a.fields("args")?;
            let url = a.text("url")?.unwrap_or_default().trim().to_string();
            if url.is_empty() {
                return Err(Failure::bad("Enter an address"));
            }
            if !(url.contains("://") || url.starts_with("magnet:")) {
                return Err(Failure::bad(NOT_AN_ADDRESS));
            }
            let item = NewItem {
                url,
                referer: a.get("referer")?,
                username: a.text("username")?,
                password: a.get("password")?,
                file_name: a.text("fileName")?,
                ..Default::default()
            };
            json(core.capture(item, CaptureSource::Manual))
        }
        "get_capture" => json(core.pending_capture(&a.get::<String>("id")?)),
        "confirm_capture" => tried(core.confirm_capture(a.get("decision")?)),
        "cancel_capture" => json(core.cancel_capture(&a.get::<String>("id")?)),
        "reprobe_capture" => json(core.reprobe_capture(
            &a.get::<String>("id")?,
            a.get("username")?,
            a.get("password")?,
        )),
        "zip_contents" => tried(core.zip_contents(&a.get::<String>("id")?).await),
        "extract_zip_file" => {
            let (id, index): (String, u32) = (a.get("id")?, a.get("index")?);
            tried(
                core.extract_zip_file(&id, index, &a.get::<PathBuf>("dir")?)
                    .await,
            )
        }
        "cancel_zip_file" => json(core.cancel_zip_file(&a.get::<String>("id")?, a.get("index")?)),
        "batch_from_pattern" => tried(core.batch_from_pattern(&a.get::<String>("pattern")?)),
        "batch_from_text" => {
            let text: String = a.get("text")?;
            let entries: Vec<BatchEntry> = text
                .split_whitespace()
                .filter(|t| t.contains("://") || t.starts_with("magnet:"))
                .map(|url| BatchEntry {
                    url: url.into(),
                    ..Default::default()
                })
                .collect();
            if entries.is_empty() {
                return Err(Failure::bad("No addresses found"));
            }
            json(core.open_batch("Links from text".into(), None, entries))
        }
        "get_batch" => json(core.pending_batch(&a.get::<String>("id")?)),
        "batch_link_size" => {
            let (id, url): (String, String) = (a.get("id")?, a.get("url")?);
            json(core.batch_link_size(&id, &url).await)
        }
        "confirm_batch" => tried(core.confirm_batch(a.get("decision")?).map(|v| v.len())),
        "cancel_batch" => json(core.cancel_batch(&a.get::<String>("id")?)),
        "get_video" => json(core.pending_video(&a.get::<String>("id")?)),
        "open_video_url" => json(core.open_video(a.get("url")?, None, Vec::new(), None)),
        "probe_video" => detailed(core.probe_video_for_window(&a.get::<String>("url")?).await),
        "confirm_video" => tried(core.confirm_video(a.get("decision")?).map(|v| v.len())),
        "cancel_video" => json(core.cancel_video(&a.get::<String>("id")?)),
        "video_file_exists" => {
            let (dir, name): (_, String) = (a.get("saveDir")?, a.get("fileName")?);
            json(core.video_file_exists(dir, &name, a.get("audio")?))
        }
        "add_subtitles" => {
            let mut a = a.fields("args")?;
            let url: String = a.get("url")?;
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(Failure::bad(NOT_AN_ADDRESS));
            }
            let item = NewItem {
                url,
                kind: Some(ItemKind::Http),
                file_name: Some(a.get("fileName")?),
                save_dir: a.text("saveDir")?.map(PathBuf::from),
                category: Some("video".into()),
                referer: a.get("referer")?,
                ..Default::default()
            };
            tried(core.add_items(vec![item], StartMode::Now).map(|v| v.len()))
        }
        "add_stream" => {
            let mut a = a.fields("args")?;
            let stream: SniffedStream = a.get("stream")?;
            tried(core.add_stream(stream, a.get("pageUrl")?, a.get("title")?, StartMode::Now))
        }
        "inspect_torrent" => detailed(core.inspect_torrent(a.get("source")?).await),
        "read_torrent_file" => {
            let bytes = tokio::fs::read(a.get::<PathBuf>("path")?).await;
            json(TorrentSource::File(bytes.map_err(Failure::bad)?))
        }
        "torrent_files" => detailed(
            core.torrent_files(&a.get::<String>("id")?)
                .await
                .map(|(meta, selected)| json!({"meta": meta, "selected": selected})),
        ),
        "set_torrent_files" => {
            let id: String = a.get("id")?;
            detailed(core.set_torrent_files(&id, a.get("files")?).await)
        }
        "add_torrent" => {
            let mut a = a.fields("args")?;
            tried(core.add_torrent(
                a.get("source")?,
                a.get("name")?,
                a.get("size")?,
                a.get("onlyFiles")?,
                a.get("saveDir")?,
                a.get("category")?,
                a.get::<Option<StartMode>>("mode")?.unwrap_or_default(),
            ))
        }
        "hf_context" => json(core.hf_context()),
        "hf_repo" => tried(core.hf_repo(&a.get::<String>("input")?).await),
        "hf_search" => tried(core.hf_search(&a.get::<String>("query")?).await),
        "hf_present" => {
            let mut a = a.fields("args")?;
            let (kind, folder, files) = (a.get("kind")?, a.get("folder")?, a.get("files")?);
            let (id, sha): (String, String) = (a.get("id")?, a.get("sha")?);
            json(
                blocking(move || {
                    let (folder, files): (PathBuf, Vec<_>) = (folder, files);
                    core.hf_present(kind, &id, &sha, &folder, &files)
                })
                .await?,
            )
        }
        "hf_add" => tried(core.hf_add(a.get("args")?)),

        // ----- the list
        "start_items" => json(core.start_items(&a.get::<Vec<String>>("ids")?)),
        "pause_items" => json(core.pause_items(&a.get::<Vec<String>>("ids")?)),
        "pause_all" => json(core.pause_all()),
        "resume_all" => json(core.resume_all()),
        "delete_items" => {
            let ids: Vec<String> = a.get("ids")?;
            let (files, permanent) = (a.get("deleteFiles")?, a.get("permanent")?);
            tried(core.delete_items(&ids, files, permanent).await)
        }
        "restore_items" => json(core.restore_items(&a.get::<Vec<String>>("ids")?)),
        "empty_trash" => tried(core.empty_trash().await),
        "remove_completed" => tried(core.remove_completed().await),
        "remove_deleted_files" => json(core.remove_deleted_files().await),
        "remove_old_finished" => json(core.remove_old_finished().await),
        "set_pinned" => json(core.set_pinned(&a.get::<Vec<String>>("ids")?, a.get("pinned")?)),
        "missing_files" => json(blocking(move || core.missing_files()).await?),
        "statistics" => tried(core.statistics()),
        "clear_statistics" => tried(core.clear_statistics()),
        "redownload" => tried(core.redownload(&a.get::<String>("id")?)),
        "update_item" => tried(core.update_item(&a.get::<String>("id")?, a.get("patch")?)),
        "item_details" => json(core.item_details(&a.get::<String>("id")?)),
        "extract_item" => {
            let id: String = a.get("id")?;
            let remember: Option<bool> = a.get("remember")?;
            let password = a.get("password")?;
            detailed(
                core.extract_item(&id, password, remember.unwrap_or(false))
                    .await,
            )
        }
        "move_to_folder" => {
            let (ids, dir): (Vec<String>, PathBuf) = (a.get("ids")?, a.get("dir")?);
            json(blocking(move || core.move_to_folder(&ids, &dir)).await?)
        }

        // ----- queues, categories
        "assign_to_queue" => {
            json(core.assign_to_queue(&a.get::<Vec<String>>("ids")?, a.get("queueId")?))
        }
        "move_in_queue" => json(core.move_in_queue(&a.get::<Vec<String>>("ids")?, a.get("delta")?)),
        "upsert_queue" => {
            let queues = core.upsert_queue(a.get("queue")?);
            core.arm_wake_timers();
            tried(queues)
        }
        "delete_queue" => tried(core.delete_queue(&a.get::<String>("id")?)),
        "start_queue" => json(core.start_queue(&a.get::<String>("id")?)),
        "stop_queue" => json(core.stop_queue(&a.get::<String>("id")?)),
        "next_schedule_runs" => json(core.next_schedule_runs()),
        "when_done" => json(core.when_done()),
        "set_when_done" => json(core.set_when_done(a.get("action")?)),
        "cancel_post_action" => json(core.cancel_post_action()),
        "upsert_category" => tried(core.upsert_category(a.get("category")?)),
        "delete_category" => tried(core.delete_category(&a.get::<String>("id")?)),

        // ----- site grabber
        "grabber_projects" => json(core.grabber_projects()),
        "start_grabber" => {
            tried(core.start_grabber(a.get("projectId")?, a.get("name")?, a.get("config")?))
        }
        "stop_grabber" => json(core.stop_grabber(&a.get::<String>("projectId")?)),
        "delete_grabber_project" => {
            tried(core.delete_grabber_project(&a.get::<String>("projectId")?))
        }
        "download_grabbed" => {
            let (id, urls): (String, Vec<String>) = (a.get("projectId")?, a.get("urls")?);
            let mode: Option<StartMode> = a.get("mode")?;
            let added = core.download_grabbed(
                &id,
                &urls,
                a.get("saveDir")?,
                a.get("keepStructure")?,
                mode.unwrap_or(StartMode::Now),
            );
            tried(added.map(|v| v.len()))
        }

        // ----- tools: convert, make smaller, ZIP
        "media_inspect" => json(core.media_inspect(a.get("paths")?).await),
        "media_plan" => {
            let files: Vec<_> = a.get("files")?;
            json(core.media_plan(&files, a.get("targetBytes")?))
        }
        "media_start" => tried(core.media_start(a.get("request")?)),
        "media_cancel" => json(core.media_cancel(&a.get::<String>("id")?)),
        "media_jobs" => json(core.media_jobs()),
        "media_clear" => json(core.media_clear()),
        "tool_status" => json(core.tool_status().await),
        "ensure_tools" => detailed(core.ensure_tools().await),
        "update_ytdlp" => detailed(core.update_ytdlp().await),

        // ----- the server itself
        "import_list" => tried(core.import_list(&read_text(&mut a).await?)),
        "import_settings" => tried(core.import_settings(&read_text(&mut a).await?)),
        "list_networks" => detailed(core.networks().await),
        "free_space" => json(prism_core::platform::available_space(
            &a.get::<PathBuf>("path")?,
        )),
        "data_dir" => json(&s.data_dir),
        // The browser extension talks to an app on the same computer.
        "integration_status" | "repair_integration" => json(json!({
            "browsers": [],
            "extensionConnected": false,
            "appVersion": prism_core::APP_VERSION,
        })),
        "app_run_id" => {
            static RUN: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
            json(RUN.get_or_init(now_ms))
        }
        // The image is what gets updated.
        "check_update" | "announcements_feed" | "announcements_check" => Ok(Value::Null),
        _ => {
            tracing::info!("the interface asked for {command}, which a server doesn't have");
            Err(Failure(
                StatusCode::NOT_IMPLEMENTED,
                "Not available on a server".into(),
            ))
        }
    }
}

async fn read_text(a: &mut Args) -> Result<String, Failure> {
    let path: PathBuf = a.get("path")?;
    tokio::fs::read_to_string(path).await.map_err(Failure::bad)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(Failure::bad)
}
