//! Code-mode response headers use the host measurement and completed handler timing.
//! Content is already truncated; only the bounded header changes at completion.

use std::time::Duration;

use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolResultSnapshot;

use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;

pub(super) struct CodeModeToolOutput {
    output: FunctionToolOutput,
    status: String,
    host_duration: Option<Duration>,
}

impl CodeModeToolOutput {
    pub(super) fn new(
        mut output: FunctionToolOutput,
        status: String,
        wall_time: Duration,
        host_duration: Option<Duration>,
    ) -> Self {
        // Use the host-only header when overhead is hidden or host timing is unavailable.
        let wall_time_seconds = (wall_time.as_secs_f32() * 10.0).round() / 10.0;
        let header = format!("{status}\nWall time {wall_time_seconds:.1} seconds\nOutput:\n");
        if let Some(raw_script_text) = output.raw_text_before_truncation.as_mut() {
            *raw_script_text = if raw_script_text.is_empty() {
                header.clone()
            } else {
                format!("{header}\n{raw_script_text}")
            };
        }
        output.body.insert(
            /*index*/ 0,
            FunctionCallOutputContentItem::InputText { text: header },
        );
        Self {
            output,
            status,
            host_duration,
        }
    }
}

impl ToolOutput for CodeModeToolOutput {
    fn log_output(&self) -> String {
        self.output.log_output()
    }

    fn success_for_logging(&self) -> bool {
        self.output.success_for_logging()
    }

    fn set_handler_duration_ms(&mut self, handler_duration_ms: u64) {
        let Some(host_duration) = self.host_duration else {
            return;
        };
        let total_seconds = handler_duration_ms as f64 / 1_000.0;
        let host_seconds = host_duration.as_secs_f64();
        // Match the logged measurements before rounding. Millisecond quantization of the
        // outer measurement can legitimately produce a small negative difference.
        let overhead_seconds = total_seconds - host_seconds;
        let status = &self.status;
        let previous_header = match self.output.body.first() {
            Some(FunctionCallOutputContentItem::InputText { text }) => text.clone(),
            _ => String::new(),
        };
        let next_header = format!(
            "{status}\nWall time {total_seconds:.3} seconds (code-mode {host_seconds:.3} seconds; overhead {overhead_seconds:.3} seconds)\nOutput:\n"
        );
        if let Some(raw_text) = self.output.raw_text_before_truncation.as_mut()
            && !previous_header.is_empty()
            && let Some(rest) = raw_text.strip_prefix(&previous_header)
        {
            *raw_text = format!("{next_header}{rest}");
        }
        // The constructor owns this slot; script text and media stay untouched.
        self.output.body[0] = FunctionCallOutputContentItem::InputText { text: next_header };
    }

    fn raw_text_snapshot(&self) -> Option<ToolResultSnapshot> {
        self.output.raw_text_snapshot()
    }

    fn response_with_replacement(
        &self,
        call_id: &str,
        payload: &ToolPayload,
        text: &str,
    ) -> Option<ResponseInputItem> {
        let mut body = Vec::with_capacity(self.output.body.len().max(2));
        if let Some(header) = self.output.body.first() {
            body.push(header.clone());
        }
        body.push(FunctionCallOutputContentItem::InputText {
            text: text.to_string(),
        });
        for item in self.output.body.iter().skip(1) {
            if !matches!(item, FunctionCallOutputContentItem::InputText { .. }) {
                body.push(item.clone());
            }
        }
        let replaced = FunctionToolOutput::from_content(body, self.output.success);
        Some(replaced.to_response_item(call_id, payload))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        self.output.to_response_item(call_id, payload)
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
