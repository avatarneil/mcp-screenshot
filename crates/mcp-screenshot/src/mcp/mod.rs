use crate::screenshot::{ScreenshotError, ScreenshotProvider};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};

const JSON_RPC_VERSION: &str = "2.0";

/// Main server responsible for handling the MCP JSON-RPC interaction over stdio.
pub struct Server {
    screenshot_provider: Arc<dyn ScreenshotProvider>,
}

impl Server {
    pub fn new(screenshot_provider: Arc<dyn ScreenshotProvider>) -> Self {
        Self {
            screenshot_provider,
        }
    }

    pub async fn run(&mut self) -> anyhow::Result<()> {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();

        let mut reader = BufReader::new(stdin);
        let mut writer = BufWriter::new(stdout);

        while let Some((message, transport)) = read_message(&mut reader).await? {
            let response = match self.handle_message(&message).await {
                Ok(Some(payload)) => payload,
                Ok(None) => continue,
                Err(err) => {
                    tracing::error!("failed to handle message: {err:?}");
                    build_error_response(Value::Null, -32603, "internal error", None)
                }
            };

            match transport {
                TransportMode::Plain => {
                    writer.write_all(response.as_bytes()).await?;
                    writer.write_all(b"\n").await?;
                }
                TransportMode::Framed => {
                    let bytes = response.as_bytes();
                    writer
                        .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
                        .await?;
                    writer.write_all(bytes).await?;
                }
            }

            writer.flush().await?;
        }

        Ok(())
    }

    async fn handle_message(&self, raw: &str) -> anyhow::Result<Option<String>> {
        let value: Value = match serde_json::from_str(raw) {
            Ok(val) => val,
            Err(err) => {
                tracing::warn!("invalid JSON received: {err}");
                let payload = build_error_response(
                    Value::Null,
                    -32700,
                    "parse error",
                    Some(Value::String(err.to_string())),
                );
                return Ok(Some(payload));
            }
        };

        let method = match value.get("method").and_then(|m| m.as_str()) {
            Some(method) => method,
            None => {
                tracing::debug!("ignoring message without method field");
                return Ok(None);
            }
        };

        let id = value.get("id").cloned();
        let is_notification = id.is_none();
        let id_value = id.clone().unwrap_or(Value::Null);
        let params = value
            .get("params")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));

        if is_notification {
            match method {
                "notifications/initialized" => {
                    tracing::debug!("client initialized notification received");
                }
                other => {
                    tracing::debug!("ignoring notification {other}");
                }
            }
            return Ok(None);
        }

        match method {
            "initialize" | "session/initialize" => {
                let requested_protocol = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2025-06-18");

                let result = build_success_response(
                    id_value,
                    json!({
                        "protocolVersion": requested_protocol,
                        "capabilities": {
                            "tools": {
                                "call": true,
                                "list": true,
                                "callTool": {},
                                "listTools": {}
                            }
                        },
                        "serverInfo": {
                            "name": "mcp-screenshot",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }),
                );
                Ok(Some(result))
            }
            "list_tools" | "tools/list" => {
                let result = build_success_response(
                    id_value,
                    json!({
                        "tools": [
                            {
                                "name": "request_screenshot",
                                "description": "Prompt the user to capture a screenshot region on their desktop and return it as a PNG image encoded in base64.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {},
                                    "additionalProperties": false
                                },
                                "outputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "content": {
                                            "type": "array",
                                            "items": {
                                                "type": "object",
                                                "properties": {
                                                    "type": {
                                                        "type": "string",
                                                        "const": "image"
                                                    },
                                                    "mimeType": {
                                                        "type": "string",
                                                        "enum": ["image/png"]
                                                    },
                                                    "encoding": {
                                                        "type": "string",
                                                        "const": "base64"
                                                    },
                                                    "data": {
                                                        "type": "string",
                                                        "description": "PNG image data encoded as a base64 string"
                                                    },
                                                    "width": {
                                                        "type": "integer",
                                                        "minimum": 1
                                                    },
                                                    "height": {
                                                        "type": "integer",
                                                        "minimum": 1
                                                    },
                                                    "description": {
                                                        "type": "string"
                                                    }
                                                },
                                                "required": ["type", "mimeType", "encoding", "data"],
                                                "additionalProperties": false
                                            }
                                        }
                                    },
                                    "required": ["content"],
                                    "additionalProperties": false
                                }
                            }
                        ]
                    }),
                );
                Ok(Some(result))
            }
            "prompts/list" | "list_prompts" => {
                let result = build_success_response(
                    id_value,
                    json!({
                        "prompts": []
                    }),
                );
                Ok(Some(result))
            }
            "resources/list" | "list_resources" => {
                let result = build_success_response(
                    id_value,
                    json!({
                        "resources": []
                    }),
                );
                Ok(Some(result))
            }
            "call_tool" | "tools/call" => {
                let (tool_name, arguments) = parse_tool_call(params)?;
                let response = self.handle_tool_call(id_value, tool_name, arguments).await;
                Ok(Some(response))
            }
            _ => {
                let response = build_error_response(
                    id_value,
                    -32601,
                    "method not found",
                    Some(Value::String(method.to_owned())),
                );
                Ok(Some(response))
            }
        }
    }

    async fn handle_tool_call(&self, id: Value, tool_name: String, arguments: Value) -> String {
        match tool_name.as_str() {
            "request_screenshot" => match self.invoke_screenshot(arguments).await {
                Ok(data) => build_success_response(id, data),
                Err(err) => build_error_response(id, err.code(), err.message(), err.data()),
            },
            _ => build_error_response(id, -32601, "tool not found", Some(Value::String(tool_name))),
        }
    }

    async fn invoke_screenshot(&self, arguments: Value) -> Result<Value, McpToolError> {
        if let Value::Object(map) = &arguments {
            if !map.is_empty() {
                return Err(McpToolError::invalid_arguments(
                    "request_screenshot does not accept parameters",
                ));
            }
        } else if !arguments.is_null() {
            return Err(McpToolError::invalid_arguments(
                "request_screenshot expects an object parameter",
            ));
        }

        match self.screenshot_provider.request_screenshot().await {
            Ok(data) => Ok(json!({
                "content": [
                    build_image_payload(data)
                ]
            })),
            Err(err) => Err(McpToolError::from_screenshot_error(err)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum TransportMode {
    Plain,
    Framed,
}

async fn read_message<R>(
    reader: &mut BufReader<R>,
) -> anyhow::Result<Option<(String, TransportMode)>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut line = String::new();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line).await?;
        if bytes_read == 0 {
            return Ok(None);
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return Ok(Some((trimmed.to_owned(), TransportMode::Plain)));
        }

        if trimmed.to_ascii_lowercase().starts_with("content-length:") {
            let (_, value) = trimmed
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("invalid Content-Length header"))?;
            let content_length: usize = value
                .trim()
                .parse()
                .map_err(|err| anyhow::anyhow!("failed to parse Content-Length header: {err}"))?;

            // Consume any remaining headers until the blank separator line.
            loop {
                line.clear();
                let header_bytes = reader.read_line(&mut line).await?;
                if header_bytes == 0 {
                    return Ok(None);
                }

                if line.trim().is_empty() {
                    break;
                }
            }

            let mut buffer = vec![0u8; content_length];
            reader.read_exact(&mut buffer).await?;
            let message = String::from_utf8_lossy(&buffer).into_owned();
            return Ok(Some((message, TransportMode::Framed)));
        }

        tracing::warn!("ignoring unexpected input line: {trimmed}");
    }
}

fn parse_tool_call(params: Value) -> anyhow::Result<(String, Value)> {
    let map = match params {
        Value::Object(map) => map,
        other => {
            return Err(anyhow::anyhow!(
                "tool call params must be an object, received {other:?}"
            ));
        }
    };

    let tool_name = map
        .get("name")
        .or_else(|| map.get("tool"))
        .or_else(|| map.get("toolName"))
        .or_else(|| map.get("tool_name"))
        .and_then(|val| val.as_str())
        .ok_or_else(|| anyhow::anyhow!("tool call missing name field"))?
        .to_owned();

    let arguments = map
        .get("arguments")
        .or_else(|| map.get("input"))
        .or_else(|| map.get("params"))
        .or_else(|| map.get("parameters"))
        .cloned()
        .unwrap_or(Value::Null);

    Ok((tool_name, arguments))
}

fn build_success_response(id: Value, result: Value) -> String {
    serde_json::to_string(&JsonRpcResponse::Success {
        jsonrpc: JSON_RPC_VERSION,
        id,
        result,
    })
    .expect("serializing JSON-RPC success response never fails")
}

fn build_error_response(id: Value, code: i64, message: &str, data: Option<Value>) -> String {
    serde_json::to_string(&JsonRpcResponse::Error {
        jsonrpc: JSON_RPC_VERSION,
        id,
        error: JsonRpcErrorObject {
            code,
            message: message.to_owned(),
            data,
        },
    })
    .expect("serializing JSON-RPC error response never fails")
}

fn build_image_payload(data: crate::screenshot::ScreenshotData) -> Value {
    let mut payload = json!({
        "type": "image",
        "mimeType": data.mime,
        "encoding": "base64",
        "data": data.image_base64,
        "description": "Screenshot captured via mcp-screenshot"
    });

    if let Value::Object(ref mut map) = payload {
        if let Some(width) = data.width {
            map.insert(
                "width".to_string(),
                Value::Number(serde_json::Number::from(width)),
            );
        }

        if let Some(height) = data.height {
            map.insert(
                "height".to_string(),
                Value::Number(serde_json::Number::from(height)),
            );
        }
    }

    payload
}

#[derive(Serialize)]
#[serde(untagged)]
enum JsonRpcResponse {
    Success {
        jsonrpc: &'static str,
        id: Value,
        result: Value,
    },
    Error {
        jsonrpc: &'static str,
        id: Value,
        error: JsonRpcErrorObject,
    },
}

#[derive(Serialize)]
struct JsonRpcErrorObject {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

struct McpToolError {
    code: i64,
    message: &'static str,
    detail: Option<String>,
}

impl McpToolError {
    fn invalid_arguments(detail: &'static str) -> Self {
        Self {
            code: -32602,
            message: "invalid params",
            detail: Some(detail.to_owned()),
        }
    }

    fn from_screenshot_error(err: ScreenshotError) -> Self {
        match err {
            ScreenshotError::Cancelled => Self {
                code: -32000,
                message: "screenshot cancelled",
                detail: None,
            },
            ScreenshotError::Timeout => Self {
                code: -32001,
                message: "screenshot timed out",
                detail: None,
            },
            ScreenshotError::NotAvailable => Self {
                code: -32002,
                message: "screenshot not available",
                detail: None,
            },
            ScreenshotError::PermissionDenied => Self {
                code: -32003,
                message: "screen recording permission denied",
                detail: None,
            },
            ScreenshotError::Failed { reason } => Self {
                code: -32004,
                message: "screenshot failed",
                detail: Some(reason),
            },
        }
    }

    fn code(&self) -> i64 {
        self.code
    }

    fn message(&self) -> &'static str {
        self.message
    }

    fn data(&self) -> Option<Value> {
        self.detail.clone().map(Value::String)
    }
}
