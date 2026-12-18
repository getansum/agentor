use super::{McpError, Value, json};

impl McpError {
    /// Model-facing diagnostics use only local messages and numeric JSON-RPC codes.
    /// Task polling can submit input, so it is not a read for retry purposes.
    pub fn diagnostic(&self, operation: &str) -> Value {
        let read = matches!(
            operation,
            "mcp_tools"
                | "mcp_resources"
                | "mcp_resource_templates"
                | "mcp_read_resource"
                | "mcp_prompts"
                | "mcp_get_prompt"
                | "mcp_complete"
        );
        let uncertain = "Check whether the operation took effect before repeating it.";
        let (code, safe_to_retry, hint) = match self {
            Self::UnknownServer => (
                "mcp_unknown_server",
                false,
                "Choose a server from mcp_servers.",
            ),
            Self::Disabled => ("mcp_disabled", false, "Respect the operator's restriction."),
            Self::InvalidCommand => (
                "mcp_invalid_command",
                false,
                "Check the management command.",
            ),
            Self::InvalidCursor => (
                "mcp_invalid_cursor",
                false,
                "Restart mcp_tools without a cursor.",
            ),
            Self::Token | Self::OAuth(_) => (
                "mcp_auth",
                false,
                "Ask the operator to check authentication. Do not send credentials in tool arguments.",
            ),
            Self::Connect => (
                "mcp_connect",
                true,
                "Check mcp_servers and connectivity. The request was not sent.",
            ),
            Self::Rejected(-32002) if operation == "mcp_read_resource" => (
                "mcp_resource_not_found",
                false,
                "Check the URI against mcp_resources or mcp_resource_templates.",
            ),
            Self::Rejected(-32601) => (
                "mcp_method_not_found",
                false,
                "Check server capabilities; this method is unavailable.",
            ),
            Self::Rejected(-32602) => (
                "mcp_invalid_params",
                false,
                "Check the request against the server's advertised schema.",
            ),
            Self::Rejected(_) => (
                "mcp_rejected",
                false,
                "Check the request and server status.",
            ),
            Self::Decode(_) => (
                "mcp_decode",
                false,
                if read {
                    "Check MCP protocol compatibility."
                } else {
                    uncertain
                },
            ),
            Self::Closed => (
                "mcp_closed",
                read,
                if read {
                    "Reconnect and retry the read."
                } else {
                    uncertain
                },
            ),
            Self::Operation => (
                "mcp_operation",
                read,
                if read {
                    "Check server status and retry the read."
                } else {
                    uncertain
                },
            ),
        };
        let message = match self {
            Self::Operation if read => "MCP read did not complete".to_owned(),
            _ => self.to_string(),
        };
        let mut result = json!({
            "error": message, "code": code, "safe_to_retry": safe_to_retry, "hint": hint
        });
        if let Self::Rejected(code) = self {
            result["rpc_code"] = json!(code);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_reads_but_not_calls_can_be_repeated() {
        for error in [McpError::Closed, McpError::Operation] {
            assert_eq!(error.diagnostic("mcp_read_resource")["safe_to_retry"], true);
            for op in ["mcp_call", "mcp_task", "mcp_subscribe", "unknown"] {
                let failure = error.diagnostic(op);
                assert_eq!(failure["safe_to_retry"], false);
                assert_eq!(failure["error"], error.to_string());
                assert!(failure["hint"].is_string());
            }
        }
    }

    #[test]
    fn operation_failure_warns_about_side_effects_only_for_mutations() {
        let read = McpError::Operation.diagnostic("mcp_read_resource");
        assert_eq!(read["error"], "MCP read did not complete");
        assert_eq!(read["safe_to_retry"], true);

        let call = McpError::Operation.diagnostic("mcp_call");
        assert!(
            call["error"]
                .as_str()
                .unwrap()
                .contains("may have taken effect")
        );
        assert_eq!(call["safe_to_retry"], false);
    }

    #[test]
    fn rpc_diagnostic_drops_remote_message_and_data() {
        let error = rmcp::ServiceError::McpError(rmcp::ErrorData::invalid_params(
            "secret URL",
            Some(json!({"arguments":"secret token"})),
        ));
        let result = McpError::from(error).diagnostic("mcp_call");
        assert_eq!(result["rpc_code"], -32602);
        assert_eq!(result["code"], "mcp_invalid_params");
        assert_eq!(result["safe_to_retry"], false);
        assert!(!result.to_string().contains("secret"));
    }

    #[test]
    fn resource_not_found_is_specific_to_resource_reads() {
        let error = McpError::Rejected(-32002);
        let result = error.diagnostic("mcp_read_resource");
        assert_eq!(result["code"], "mcp_resource_not_found");
        assert_eq!(result["safe_to_retry"], false);
        assert_eq!(error.diagnostic("mcp_call")["code"], "mcp_rejected");
    }
}
