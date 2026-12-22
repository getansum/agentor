//! Borrowed observations for synchronous in-process sinks.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress<'a> {
    /// User guidance admitted at a complete tool boundary.
    Steering(&'a str),
    TextDelta(&'a str),
    /// Provider reasoning for display only. Never part of the dialogue or history.
    ReasoningDelta(&'a str),
    /// Automatic history compaction is starting, before the next model request.
    Compacting,
    ModelStepEnded,
    McpProgress(&'a str),
    ToolStarted {
        id: &'a str,
        name: &'a str,
        arguments_json: &'a str,
    },
    ToolFinished {
        id: &'a str,
        name: &'a str,
        ok: bool,
    },
    ToolSummary {
        id: &'a str,
        name: &'a str,
        summary: ToolSummary<'a>,
    },
    ToolDetail {
        id: &'a str,
        result: &'a str,
        diff: Option<&'a str>,
    },
    ToolImages {
        id: &'a str,
        images: &'a [crate::ImageRef],
    },
    HistoryFailure(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSummary<'a> {
    Done,
    Count {
        count: usize,
        unit: &'static str,
    },
    Changes {
        files: usize,
        lines: Option<(usize, usize)>,
    },
    Process {
        id: Option<u64>,
        elapsed_ms: u64,
    },
    File {
        status: &'a str,
        path: &'a str,
    },
    ProcessFailed {
        status: &'a str,
        exit_code: Option<i64>,
    },
    Error(&'a str),
}
