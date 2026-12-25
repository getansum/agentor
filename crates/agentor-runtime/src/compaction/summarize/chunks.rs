use super::*;

#[derive(Serialize)]
struct Chunk<'a> {
    previous_summary: Option<&'a str>,
    new_turns: &'a [Record<'a>],
}

#[derive(Clone, Copy, Serialize)]
#[serde(untagged)]
enum Record<'a> {
    Message {
        turn: usize,
        message: &'a Message,
    },
    Fragment {
        turn: usize,
        byte_offset: usize,
        message_fragment: &'a Message,
    },
    EncodedFragment {
        turn: usize,
        byte_offset: usize,
        message_json_fragment: &'a str,
    },
    Previous {
        byte_offset: usize,
        earlier_checkpoint_fragment: &'a str,
    },
}

pub(super) async fn summarize(
    provider: &dyn ModelProvider,
    model: &str,
    candidate: &CompactionCandidate,
    window: Option<NonZeroU32>,
    cancellation: &CancellationToken,
) -> Result<String, SummarizeError> {
    let mut fold = Fold {
        provider,
        model,
        window,
        cancellation,
        summary: None,
    };
    if let Some(previous) = candidate.previous_summary() {
        if fold.request(Some(&previous.summary), &[])?.is_some() {
            fold.summary = Some(previous.summary.clone());
        } else {
            // A checkpoint saved for a larger model is still input data, not a
            // reason to delete it or to silently ignore its covered history.
            fold.split(&previous.summary, |offset, text| Record::Previous {
                byte_offset: offset,
                earlier_checkpoint_fragment: text,
            })
            .await?;
        }
    }
    let mut batch = Vec::new();
    let mut batch_bytes = 0;
    for (turn, group) in candidate.groups().enumerate() {
        for message in group {
            check_cancellation(cancellation)?;
            let record = Record::Message { turn, message };
            let mut size = BoundedHistory(Vec::new(), MAX_HISTORY_BYTES);
            let encoded = serde_json::to_writer(&mut size, &record).map_err(encoding_error);
            match encoded {
                Ok(()) => {
                    let len = size.0.len();
                    if !batch.is_empty() && batch_bytes + len >= MAX_HISTORY_BYTES {
                        fold.flush(&mut batch).await?;
                        batch_bytes = 0;
                    }
                    batch_bytes += len;
                    batch.push(record);
                }
                Err(SummarizeError::HistoryTooLarge) => {
                    fold.flush(&mut batch).await?;
                    batch_bytes = 0;
                    fold.split_message(turn, message).await?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    fold.flush(&mut batch).await?;
    check_cancellation(cancellation)?;
    fold.summary.ok_or(SummarizeError::EmptySummary)
}

struct Fold<'a> {
    provider: &'a dyn ModelProvider,
    model: &'a str,
    window: Option<NonZeroU32>,
    cancellation: &'a CancellationToken,
    summary: Option<String>,
}

impl Fold<'_> {
    async fn flush(&mut self, batch: &mut Vec<Record<'_>>) -> Result<(), SummarizeError> {
        let mut remaining = batch.as_slice();
        while let [Record::Message { turn, message }, ..] = remaining {
            check_cancellation(self.cancellation)?;
            let (count, request) = largest_fit(remaining.len(), |count| {
                self.request(self.summary.as_deref(), &remaining[..count])
            })?;
            if let Some(request) = request {
                self.advance(request).await?;
                remaining = &remaining[count..];
            } else {
                self.split_message(*turn, message).await?;
                remaining = &remaining[1..];
            }
        }
        batch.clear();
        Ok(())
    }

    async fn split_message(
        &mut self,
        turn: usize,
        message: &Message,
    ) -> Result<(), SummarizeError> {
        // Keep large text in its original role. Non-text assistant fields (e.g.
        // tool arguments) use lossless, ordered JSON fragments instead.
        let text = match message {
            Message::User { content }
            | Message::Steering { content, .. }
            | Message::System { content } => Some(content.as_str()),
            Message::Tool(result) => Some(result.content.as_str()),
            Message::Assistant(a) if a.tool_calls.is_empty() => a.content.as_deref(),
            _ => None,
        };
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            self.split_with(text, |offset, text, fold| {
                let content = text.to_owned();
                let temporary = match message {
                    Message::System { .. } => Message::System { content },
                    Message::User { .. } | Message::UserMedia { .. } => Message::User { content },
                    Message::Steering { .. } => Message::Steering {
                        content,
                        images: Vec::new(),
                    },
                    Message::Tool(result) => Message::Tool(agentor_model::ToolResult {
                        images: vec![],
                        tool_call_id: result.tool_call_id.clone(),
                        content,
                    }),
                    Message::Assistant(_) => Message::Assistant(agentor_model::AssistantMessage {
                        content: Some(content),
                        tool_calls: vec![],
                        continuation: None,
                    }),
                };
                fold.request(
                    fold.summary.as_deref(),
                    &[Record::Fragment {
                        turn,
                        byte_offset: offset,
                        message_fragment: &temporary,
                    }],
                )
            })
            .await
        } else {
            let encoded = serde_json::to_string(message).map_err(encoding_error)?;
            self.split(&encoded, |offset, text| Record::EncodedFragment {
                turn,
                byte_offset: offset,
                message_json_fragment: text,
            })
            .await
        }
    }

    async fn split(
        &mut self,
        text: &str,
        fragment: impl for<'a> Fn(usize, &'a str) -> Record<'a>,
    ) -> Result<(), SummarizeError> {
        self.split_with(text, |offset, piece, fold| {
            fold.request(fold.summary.as_deref(), &[fragment(offset, piece)])
        })
        .await
    }

    async fn split_with(
        &mut self,
        text: &str,
        fragment: impl Fn(
            usize,
            &str,
            &Self,
        )
            -> Result<Option<text_generation::PreparedTextRequest>, SummarizeError>,
    ) -> Result<(), SummarizeError> {
        let mut offset = 0;
        while offset < text.len() {
            check_cancellation(self.cancellation)?;
            let tail = &text[offset..];
            let end = tail.floor_char_boundary(tail.len().min(MAX_HISTORY_BYTES));
            let boundaries: Vec<_> = tail[..end]
                .char_indices()
                .map(|(i, _)| i)
                .chain([end])
                .collect();
            let (count, prepared) = largest_fit(boundaries.len() - 1, |count| {
                fragment(offset, &tail[..boundaries[count]], self)
            })?;
            self.advance(prepared.ok_or(SummarizeError::RequestOverBudget)?)
                .await?;
            offset += boundaries[count];
        }
        Ok(())
    }

    async fn advance(
        &mut self,
        request: text_generation::PreparedTextRequest,
    ) -> Result<(), SummarizeError> {
        self.summary = Some(generate(self.provider, request, self.cancellation).await?);
        Ok(())
    }

    fn request(
        &self,
        previous_summary: Option<&str>,
        new_turns: &[Record<'_>],
    ) -> Result<Option<text_generation::PreparedTextRequest>, SummarizeError> {
        let mut history = BoundedHistory(Vec::new(), MAX_HISTORY_BYTES);
        match serde_json::to_writer(
            &mut history,
            &Chunk {
                previous_summary,
                new_turns,
            },
        ) {
            Ok(()) => String::from_utf8(history.0)
                .map(|prompt| prepare(self.model, self.window, prompt))
                .map_err(|_| SummarizeError::EncodeHistory),
            Err(error) => match encoding_error(error) {
                SummarizeError::HistoryTooLarge => Ok(None),
                error => Err(error),
            },
        }
    }
}

fn largest_fit(
    max: usize,
    mut prepare: impl FnMut(
        usize,
    ) -> Result<Option<text_generation::PreparedTextRequest>, SummarizeError>,
) -> Result<(usize, Option<text_generation::PreparedTextRequest>), SummarizeError> {
    if let Some(request) = prepare(max)? {
        return Ok((max, Some(request)));
    }
    // The estimator need not be strictly monotone. Every selected prefix has
    // actually passed validation; a failing probe can only make it smaller.
    let (mut low, mut high, mut best) = (0, max, None);
    while low + 1 < high {
        let mid = low.midpoint(high);
        if let Some(request) = prepare(mid)? {
            low = mid;
            best = Some(request);
        } else {
            high = mid;
        }
    }
    Ok((low, best))
}
