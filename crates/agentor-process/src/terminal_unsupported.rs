use std::path::Path;

use crate::{CancellationToken, ExecTermination};

#[derive(Debug, thiserror::Error)]
#[error("interactive terminals are unavailable in Linux musl builds")]
pub struct TerminalError;

pub struct TerminalOutput {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

pub enum Terminal {}

impl Terminal {
    pub async fn spawn(
        _program: &Path,
        _args: &[String],
        _root: &Path,
    ) -> Result<Self, TerminalError> {
        Err(TerminalError)
    }

    pub async fn spawn_with_env(
        _program: &Path,
        _args: &[String],
        _root: &Path,
        _env: &[(String, String)],
    ) -> Result<Self, TerminalError> {
        Err(TerminalError)
    }

    pub async fn run(
        &self,
        _cancellation: CancellationToken,
    ) -> Result<(ExecTermination, Option<u32>), TerminalError> {
        match *self {}
    }

    pub async fn run_observed(
        &self,
        _cancellation: CancellationToken,
        _observe: impl FnMut(&[u8]) + Send,
    ) -> Result<(ExecTermination, Option<u32>), TerminalError> {
        match *self {}
    }

    pub fn output(&self) -> Result<TerminalOutput, TerminalError> {
        match *self {}
    }

    pub async fn write(&self, _text: &str) -> Result<(), TerminalError> {
        match *self {}
    }

    pub fn resize(&self, _rows: u16, _columns: u16) -> Result<(), TerminalError> {
        match *self {}
    }
}
