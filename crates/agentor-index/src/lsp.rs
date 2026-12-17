use std::{
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use async_lsp::{
    LanguageServer as _, MainLoop, ServerSocket,
    lsp_types::{
        ClientCapabilities, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
        GotoDefinitionParams, InitializeParams, InitializedParams, ReferenceContext,
        ReferenceParams, RenameParams, TextDocumentIdentifier, TextDocumentItem,
        TextDocumentPositionParams, Url, WorkspaceFolder, notification::PublishDiagnostics,
    },
};
use serde_json::Value;
use thiserror::Error;
use tokio::{
    process::{Child, Command},
    sync::broadcast,
    task::JoinHandle,
};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub use async_lsp::lsp_types::Position;

const DEADLINE: Duration = Duration::from_secs(25);

pub enum Query {
    Definition(Position),
    References(Position),
    Diagnostics,
    Rename {
        position: Position,
        new_name: String,
    },
}

#[derive(Debug, Error)]
pub enum LanguageServerError {
    #[error("expected an absolute path to a language server executable")]
    Program,
    #[error("cannot represent the project path as an LSP file URI")]
    FileUri,
    #[error("could not spawn language server")]
    Spawn(#[source] std::io::Error),
    #[error("language server did not provide stdio pipes")]
    Pipes,
    #[error("language server did not complete the requested operation")]
    Protocol,
    #[error("language server did not reply before the deadline")]
    Timeout,
    #[error("language server response exceeded the tool output budget")]
    OutputLimit,
}

pub struct LanguageServer {
    program: PathBuf,
    args: Vec<String>,
    root: PathBuf,
    connection: Option<Connection>,
}

struct Connection {
    socket: ServerSocket,
    task: JoinHandle<async_lsp::Result<()>>,
    _child: Child,
    diagnostics: broadcast::Sender<async_lsp::lsp_types::PublishDiagnosticsParams>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LanguageServer {
    pub fn new(
        root: &Path,
        program: PathBuf,
        args: Vec<String>,
    ) -> Result<Self, LanguageServerError> {
        if !program.is_absolute()
            || cfg!(windows)
                && !program
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(LanguageServerError::Program);
        }
        Ok(Self {
            program,
            args,
            root: root.to_owned(),
            connection: None,
        })
    }

    /// Query the current text, including changes not yet known to the server. An
    /// interrupted request drops the connection so a later query starts cleanly.
    pub async fn query(
        &mut self,
        path: &Path,
        language: String,
        text: String,
        request: Query,
    ) -> Result<Value, LanguageServerError> {
        let mut connection = match self.connection.take() {
            Some(connection) if !connection.task.is_finished() => connection,
            _ => tokio::time::timeout(DEADLINE, self.connect())
                .await
                .map_err(|_| LanguageServerError::Timeout)??,
        };
        let uri = file_uri(path)?;
        let mut diagnostics = connection.diagnostics.subscribe();
        connection
            .socket
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: language,
                    version: 1,
                    text,
                },
            })
            .map_err(|_| LanguageServerError::Protocol)?;
        let document = TextDocumentIdentifier::new(uri.clone());
        let response = tokio::time::timeout(DEADLINE, async {
            match request {
                Query::Definition(position) => {
                    let response = connection
                        .socket
                        .definition(GotoDefinitionParams {
                            text_document_position_params: TextDocumentPositionParams::new(
                                document.clone(),
                                position,
                            ),
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .map_err(|_| LanguageServerError::Protocol)?;
                    serde_json::to_value(response).map_err(|_| LanguageServerError::Protocol)
                }
                Query::References(position) => {
                    let response = connection
                        .socket
                        .references(ReferenceParams {
                            text_document_position: TextDocumentPositionParams::new(
                                document.clone(),
                                position,
                            ),
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                            context: ReferenceContext {
                                include_declaration: false,
                            },
                        })
                        .await
                        .map_err(|_| LanguageServerError::Protocol)?;
                    serde_json::to_value(response).map_err(|_| LanguageServerError::Protocol)
                }
                Query::Rename { position, new_name } => {
                    let edits = connection
                        .socket
                        .rename(RenameParams {
                            text_document_position: TextDocumentPositionParams::new(
                                document.clone(),
                                position,
                            ),
                            new_name,
                            work_done_progress_params: Default::default(),
                        })
                        .await
                        .map_err(|_| LanguageServerError::Protocol)?;
                    serde_json::to_value(edits).map_err(|_| LanguageServerError::Protocol)
                }
                Query::Diagnostics => loop {
                    let response = diagnostics
                        .recv()
                        .await
                        .map_err(|_| LanguageServerError::Protocol)?;
                    if response.uri == uri {
                        break serde_json::to_value(response.diagnostics)
                            .map_err(|_| LanguageServerError::Protocol);
                    }
                },
            }
        })
        .await
        .map_err(|_| LanguageServerError::Timeout)?;
        connection
            .socket
            .did_close(DidCloseTextDocumentParams {
                text_document: document,
            })
            .map_err(|_| LanguageServerError::Protocol)?;
        self.connection = Some(connection);
        let response = response?;
        if response.to_string().len() > 64 * 1024 {
            return Err(LanguageServerError::OutputLimit);
        }
        Ok(response)
    }

    pub fn disconnect(&mut self) {
        self.connection = None;
    }

    async fn connect(&self) -> Result<Connection, LanguageServerError> {
        let root = file_uri(&self.root)?;
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(LanguageServerError::Spawn)?;
        let stdout = child.stdout.take().ok_or(LanguageServerError::Pipes)?;
        let stdin = child.stdin.take().ok_or(LanguageServerError::Pipes)?;
        let (diagnostics, _) = broadcast::channel(8);
        let (mainloop, socket) = MainLoop::new_client(|_| {
            let mut router = async_lsp::router::Router::new(diagnostics.clone());
            router.notification::<PublishDiagnostics>(|sender, params| {
                let _sent = sender.send(params);
                ControlFlow::Continue(())
            });
            router.unhandled_notification(|_, _| ControlFlow::Continue(()));
            router
        });
        let task = tokio::spawn(mainloop.run_buffered(stdout.compat(), stdin.compat_write()));
        let mut connection = Connection {
            socket,
            task,
            _child: child,
            diagnostics,
        };
        #[allow(deprecated)]
        let params = InitializeParams {
            root_uri: Some(root.clone()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root,
                name: "project".into(),
            }]),
            capabilities: ClientCapabilities::default(),
            ..InitializeParams::default()
        };
        connection
            .socket
            .initialize(params)
            .await
            .map_err(|_| LanguageServerError::Protocol)?;
        connection
            .socket
            .initialized(InitializedParams {})
            .map_err(|_| LanguageServerError::Protocol)?;
        Ok(connection)
    }
}

fn file_uri(path: &Path) -> Result<Url, LanguageServerError> {
    Url::from_file_path(path).map_err(|()| LanguageServerError::FileUri)
}
