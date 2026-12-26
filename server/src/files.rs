//! The server's folders and files: what the app's file dialogs choose from, and downloads to the
//! browser.

use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path as FsPath, PathBuf};

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{Failure, Shared};

#[derive(Deserialize)]
pub struct At {
    path: PathBuf,
}

/// The real path. Prism's own data (saved passwords, cookies) is not for browsing.
fn resolve(data_dir: &FsPath, path: &FsPath) -> Result<PathBuf, Failure> {
    let real = path
        .canonicalize()
        .map_err(|_| Failure::missing("It isn't there any more"))?;
    let data = data_dir.canonicalize().map_err(Failure::bad)?;
    if real.starts_with(data) {
        return Err(Failure(
            StatusCode::FORBIDDEN,
            "That is Prism's own folder".into(),
        ));
    }
    Ok(real)
}

/// A name for one file or folder: no way out of the folder it goes into.
fn plain_name(name: &str) -> Result<&str, Failure> {
    let mut parts = FsPath::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(n)), None) if n == name => Ok(name),
        _ => Err(Failure::bad("That name can't be used")),
    }
}

async fn send(path: PathBuf, req: Request) -> Result<Response, Failure> {
    if path.is_dir() {
        return Err(Failure::bad(format!(
            "It is a folder on the server: {}",
            path.display()
        )));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = utf8_percent_encode(&name, NON_ALPHANUMERIC);
    let disposition = format!("attachment; filename*=UTF-8''{name}");
    let mut res = ServeFile::new(&path)
        .oneshot(req)
        .await
        .map_err(Failure::bad)?
        .into_response();
    let headers = res.headers_mut();
    let value = HeaderValue::from_str(&disposition).map_err(Failure::bad)?;
    headers.insert(header::CONTENT_DISPOSITION, value);
    // Even opened in the browser, a downloaded page doesn't run as part of Prism.
    let sandbox = HeaderValue::from_static("sandbox; default-src 'none'");
    headers.insert(header::CONTENT_SECURITY_POLICY, sandbox);
    Ok(res)
}

/// A finished download.
pub async fn item(
    State(s): Shared,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response, Failure> {
    let item = s.core.item(&id).ok_or(Failure::missing("unknown item"))?;
    if item.status != prism_core::model::Status::Completed {
        return Err(Failure::bad("The download isn't finished"));
    }
    send(resolve(&s.data_dir, &item.path())?, req).await
}

/// Another file: what Tools made.
pub async fn file(
    State(s): Shared,
    Query(at): Query<At>,
    req: Request,
) -> Result<Response, Failure> {
    send(resolve(&s.data_dir, &at.path)?, req).await
}

#[derive(Serialize)]
pub struct Listing {
    path: PathBuf,
    parent: Option<PathBuf>,
    folders: Vec<String>,
    files: Vec<String>,
}

pub async fn list(State(s): Shared, Query(at): Query<At>) -> Result<Json<Listing>, Failure> {
    let path = resolve(&s.data_dir, &at.path)?;
    let (mut folders, mut files) = (Vec::new(), Vec::new());
    let mut entries = tokio::fs::read_dir(&path).await.map_err(Failure::bad)?;
    while let Some(e) = entries.next_entry().await.map_err(Failure::bad)? {
        let name = e.file_name().to_string_lossy().into_owned();
        // Follows links: a mounted disk is often one.
        match tokio::fs::metadata(e.path()).await {
            _ if name.starts_with('.') => {}
            Ok(m) if m.is_dir() => folders.push(name),
            Ok(m) if m.is_file() => files.push(name),
            _ => {}
        }
    }
    folders.sort_by_key(|n| n.to_lowercase());
    files.sort_by_key(|n| n.to_lowercase());
    Ok(Json(Listing {
        parent: path.parent().map(Into::into),
        path,
        folders,
        files,
    }))
}

#[derive(Deserialize)]
pub struct Named {
    path: PathBuf,
    name: String,
}

pub async fn create_folder(
    State(s): Shared,
    Json(new): Json<Named>,
) -> Result<Json<PathBuf>, Failure> {
    let path = resolve(&s.data_dir, &new.path)?.join(plain_name(&new.name)?);
    tokio::fs::create_dir(&path).await.map_err(Failure::bad)?;
    Ok(Json(path))
}

/// A file from the user's computer, into a folder of the server. Never over another file.
pub async fn upload(
    State(s): Shared,
    Query(to): Query<Named>,
    req: Request,
) -> Result<Json<PathBuf>, Failure> {
    let folder = resolve(&s.data_dir, &to.path)?;
    let path = folder.join(plain_name(&to.name)?);
    // Under another name until it is complete, and gone if the browser goes away.
    let part = tempfile::Builder::new()
        .prefix(".upload-")
        .permissions(std::fs::Permissions::from_mode(0o644))
        .tempfile_in(&folder)
        .map_err(Failure::bad)?;
    let mut file = tokio::fs::File::from_std(part.reopen().map_err(Failure::bad)?);
    let mut body = req.into_body().into_data_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(Failure::bad)?;
        file.write_all(&chunk).await.map_err(Failure::bad)?;
    }
    file.flush().await.map_err(Failure::bad)?;
    part.persist_noclobber(&path)
        .map_err(|e| match e.error.kind() {
            std::io::ErrorKind::AlreadyExists => {
                Failure::bad("A file of that name is already there")
            }
            _ => Failure::bad(e.error),
        })?;
    Ok(Json(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_in_their_folder() {
        for bad in ["", ".", "..", "a/b", "/etc", "../a", "a/", "./a"] {
            assert!(plain_name(bad).is_err(), "{bad}");
        }
        for good in ["a", "a b.txt", "..a", "日本.zip"] {
            assert!(plain_name(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn prisms_own_data_is_out_of_reach() {
        let dir = tempfile::tempdir().unwrap();
        let (data, other) = (dir.path().join("data"), dir.path().join("downloads"));
        std::fs::create_dir_all(data.join("logs")).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(data.join("prism.db"), "x").unwrap();
        std::os::unix::fs::symlink(data.join("prism.db"), other.join("link")).unwrap();
        assert!(resolve(&data, &other).is_ok());
        assert!(resolve(&data, &data).is_err());
        assert!(resolve(&data, &data.join("prism.db")).is_err());
        assert!(resolve(&data, &other.join("../data/logs")).is_err());
        assert!(resolve(&data, &other.join("link")).is_err());
    }
}
