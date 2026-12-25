//! MCP JSON-RPC 2.0 协议骨架与数据结构。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{McpAccessMode, McpAuthSnapshot, McpContext, McpToolDispatchError};

pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;

/// JSON-RPC 2.0 请求结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
}

/// JSON-RPC 2.0 错误对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 响应结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// MCP 工具注解，供客户端区分只读/破坏性操作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct McpToolAnnotations {
    #[serde(rename = "readOnlyHint", default)]
    pub read_only_hint: bool,
    #[serde(rename = "destructiveHint", default)]
    pub destructive_hint: bool,
}

/// MCP 工具定义（`tools/list` 返回项）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: McpToolAnnotations,
}

/// MCP 工具返回内容块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum McpContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// MCP 工具调用结果（`tools/call` 的 JSON-RPC result）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolCallResult {
    pub content: Vec<McpContentBlock>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
}

/// 单条 JSON-RPC 消息处理结果：区分普通响应与无需响应体的通知确认。
#[derive(Debug, Clone, PartialEq)]
pub enum ProtocolOutcome {
    Response(JsonRpcResponse),
    AcceptedEmpty,
}

fn ok_response(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id,
        result: Some(result),
        error: None,
    }
}

fn error_response(id: Value, code: i64, message: &str) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.to_string(),
            data: None,
        }),
    }
}

fn protocol_error(code: i64, message: &str) -> JsonRpcError {
    JsonRpcError {
        code,
        message: message.to_string(),
        data: None,
    }
}

/// 处理单条 MCP JSON-RPC 2.0 消息。
pub async fn handle_jsonrpc_message(
    raw_body: &[u8],
    ctx: &McpContext,
    auth: &McpAuthSnapshot,
) -> ProtocolOutcome {
    let value: Value = match serde_json::from_slice(raw_body) {
        Ok(value) => value,
        Err(_) => {
            return ProtocolOutcome::Response(error_response(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                "Parse error",
            ));
        }
    };
    let Some(object) = value.as_object() else {
        return ProtocolOutcome::Response(error_response(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ));
    };

    let id_present = object.contains_key("id");
    let id_value = object.get("id").cloned().unwrap_or(Value::Null);
    // 显式 null、bool、对象或数组 id 均不是合法 Request id；一律 -32600。
    if id_present && !(id_value.is_string() || id_value.is_number()) {
        return ProtocolOutcome::Response(error_response(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ));
    }
    let response_id = if id_present {
        id_value.clone()
    } else {
        Value::Null
    };

    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return ProtocolOutcome::Response(error_response(
            response_id,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return ProtocolOutcome::Response(error_response(
            response_id,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ));
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    if !params.is_null() && !params.is_object() && !params.is_array() {
        return ProtocolOutcome::Response(error_response(
            response_id,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ));
    }
    let request = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        method: method.to_string(),
        params,
        id: if id_present { Some(id_value) } else { None },
    };

    if request.method == "notifications/initialized" || request.method == "notifications/cancelled"
    {
        if id_present {
            return ProtocolOutcome::Response(error_response(
                response_id,
                JSONRPC_INVALID_REQUEST,
                "Invalid Request",
            ));
        }
        return ProtocolOutcome::AcceptedEmpty;
    }

    let is_request_method = matches!(
        request.method.as_str(),
        "initialize" | "ping" | "tools/list" | "tools/call"
    );
    if is_request_method && !id_present {
        return ProtocolOutcome::Response(error_response(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ));
    }

    let outcome: Result<Value, JsonRpcError> = match request.method.as_str() {
        "initialize" => handle_initialize(&request.params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": ctx.tool_dispatcher.list_tools() })),
        "tools/call" => handle_tools_call(&request.params, ctx, auth).await,
        _ => {
            if !id_present {
                return ProtocolOutcome::AcceptedEmpty;
            }
            return ProtocolOutcome::Response(error_response(
                response_id,
                JSONRPC_METHOD_NOT_FOUND,
                "Method not found",
            ));
        }
    };

    if !id_present {
        return ProtocolOutcome::AcceptedEmpty;
    }

    match outcome {
        Ok(result) => ProtocolOutcome::Response(ok_response(response_id, result)),
        Err(error) => ProtocolOutcome::Response(JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: response_id,
            result: None,
            error: Some(error),
        }),
    }
}

fn handle_initialize(params: &Value) -> Result<Value, JsonRpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"))?;
    let requested = object
        .get("protocolVersion")
        .and_then(Value::as_str)
        .filter(|version| !version.trim().is_empty())
        .ok_or_else(|| protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"))?;
    if !object.get("capabilities").is_some_and(Value::is_object) {
        return Err(protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"));
    }
    let client_info = object
        .get("clientInfo")
        .and_then(Value::as_object)
        .ok_or_else(|| protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"))?;
    if !client_info
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty())
    {
        return Err(protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"));
    }

    let negotiated = if requested == "2025-03-26" {
        "2025-03-26"
    } else {
        "2025-06-18"
    };
    Ok(json!({
        "protocolVersion": negotiated,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "hardsub-ocr-desktop",
            "version": env!("CARGO_PKG_VERSION")
        }
    }))
}

async fn handle_tools_call(
    params: &Value,
    ctx: &McpContext,
    auth: &McpAuthSnapshot,
) -> Result<Value, JsonRpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"))?;
    let tool_name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"))?;
    let arguments = match object.get("arguments") {
        None => json!({}),
        Some(Value::Object(_)) => object
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({})),
        Some(_) => return Err(protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params")),
    };

    let Some(required_access) = ctx.tool_dispatcher.required_access(tool_name) else {
        return Err(protocol_error(JSONRPC_INVALID_PARAMS, "Unknown tool"));
    };
    if !ctx.is_accepting() || ctx.current_auth().generation != auth.generation {
        return Err(protocol_error(
            JSONRPC_INTERNAL_ERROR,
            "Request no longer authorized",
        ));
    }
    let current_auth = ctx.current_auth();
    if required_access == McpAccessMode::ReadWrite
        && current_auth.access_mode == McpAccessMode::ReadOnly
    {
        return tool_result_to_value(McpToolCallResult {
            content: vec![McpContentBlock::Text {
                text: "权限不足：当前 MCP 服务为只读模式，禁止调用写入/控制类工具。".to_string(),
            }],
            is_error: true,
        });
    }

    match ctx
        .tool_dispatcher
        .call_tool(ctx, &current_auth, tool_name, arguments)
        .await
    {
        Ok(result) => tool_result_to_value(result),
        Err(McpToolDispatchError::NotFound) => {
            Err(protocol_error(JSONRPC_INVALID_PARAMS, "Unknown tool"))
        }
        Err(McpToolDispatchError::InvalidParams(_)) => {
            Err(protocol_error(JSONRPC_INVALID_PARAMS, "Invalid params"))
        }
        Err(McpToolDispatchError::PermissionDenied(_)) => tool_result_to_value(McpToolCallResult {
            content: vec![McpContentBlock::Text {
                text: "权限不足，禁止调用该工具。".to_string(),
            }],
            is_error: true,
        }),
        Err(McpToolDispatchError::Internal(_)) => {
            Err(protocol_error(JSONRPC_INTERNAL_ERROR, "Internal error"))
        }
    }
}

fn tool_result_to_value(result: McpToolCallResult) -> Result<Value, JsonRpcError> {
    serde_json::to_value(result)
        .map_err(|_| protocol_error(JSONRPC_INTERNAL_ERROR, "Internal error"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_block_serialization_uses_mcp_shape() {
        let text = serde_json::to_value(McpContentBlock::Text {
            text: "hello".into(),
        })
        .unwrap();
        assert_eq!(text, json!({"type": "text", "text": "hello"}));

        let image = serde_json::to_value(McpContentBlock::Image {
            data: "AAAA".into(),
            mime_type: "image/jpeg".into(),
        })
        .unwrap();
        assert_eq!(
            image,
            json!({"type": "image", "data": "AAAA", "mimeType": "image/jpeg"})
        );

        let result = serde_json::to_value(McpToolCallResult {
            content: vec![McpContentBlock::Text {
                text: "failed".into(),
            }],
            is_error: true,
        })
        .unwrap();
        assert_eq!(
            result,
            json!({
                "content": [{"type": "text", "text": "failed"}],
                "isError": true
            })
        );
    }

    #[test]
    fn tool_definition_serialization_uses_camel_case_annotations() {
        let definition = McpToolDefinition {
            name: "query_logs".into(),
            description: "query logs".into(),
            input_schema: json!({"type": "object"}),
            annotations: McpToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
            },
        };
        let value = serde_json::to_value(definition).unwrap();
        assert_eq!(
            value,
            json!({
                "name": "query_logs",
                "description": "query logs",
                "inputSchema": {"type": "object"},
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false
                }
            })
        );
    }

    #[test]
    fn response_omits_unused_result_or_error_field() {
        let ok = serde_json::to_value(ok_response(json!(1), json!({}))).unwrap();
        assert_eq!(ok, json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
        let err = serde_json::to_value(error_response(
            Value::Null,
            JSONRPC_PARSE_ERROR,
            "Parse error",
        ))
        .unwrap();
        assert_eq!(
            err,
            json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32700, "message": "Parse error"}
            })
        );
    }
}
