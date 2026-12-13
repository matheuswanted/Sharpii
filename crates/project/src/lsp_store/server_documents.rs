//! dotnet-fork: documents a language server serves by URI through `workspace/textDocumentContent`
//! (LSP 3.18), such as Roslyn's source-generated files, opened from a read-only copy on disk.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use fs::Fs;
use lsp::LanguageServer;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

static SERVER_URIS_BY_COPY: LazyLock<RwLock<HashMap<PathBuf, lsp::Uri>>> =
    LazyLock::new(Default::default);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TextDocumentContentParams {
    pub uri: lsp::Uri,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TextDocumentContentResult {
    pub text: String,
}

pub(crate) enum TextDocumentContent {}

impl lsp::request::Request for TextDocumentContent {
    type Params = TextDocumentContentParams;
    type Result = TextDocumentContentResult;
    const METHOD: &'static str = "workspace/textDocumentContent";
}

pub(crate) enum TextDocumentContentRefresh {}

impl lsp::request::Request for TextDocumentContentRefresh {
    type Params = TextDocumentContentParams;
    type Result = ();
    const METHOD: &'static str = "workspace/textDocumentContent/refresh";
}

pub(crate) fn server_uri_for_copy(path: &Path) -> Option<lsp::Uri> {
    SERVER_URIS_BY_COPY.read().get(path).cloned()
}

pub(crate) fn has_copy(uri: &lsp::Uri) -> bool {
    SERVER_URIS_BY_COPY.read().contains_key(&copy_path(uri))
}

pub(crate) async fn write_copy(
    server: &LanguageServer,
    fs: &dyn Fs,
    uri: lsp::Uri,
    timeout: Duration,
) -> Result<PathBuf> {
    let content = server
        .request::<TextDocumentContent>(TextDocumentContentParams { uri: uri.clone() }, timeout)
        .await
        .into_response()
        .with_context(|| format!("fetching {uri} from {}", server.name()))?;
    let copy = copy_path(&uri);
    if fs.load(&copy).await.ok().as_ref() != Some(&content.text) {
        if let Some(folder) = copy.parent() {
            fs.create_dir(folder).await?;
        }
        fs.write(&copy, content.text.as_bytes()).await?;
    }
    SERVER_URIS_BY_COPY.write().insert(copy.clone(), uri);
    Ok(copy)
}

fn copy_path(uri: &lsp::Uri) -> PathBuf {
    let folder = format!("{:x}", Sha256::digest(uri.as_str()));
    let name = uri
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|name| !name.is_empty())
        .unwrap_or("document");
    paths::data_dir()
        .join("server_documents")
        .join(folder)
        .join(name)
}
