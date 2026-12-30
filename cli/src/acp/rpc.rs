//! JSON-RPC 2.0 as ACP frames it on stdio: one message per line.

use serde::de::DeserializeOwned;
use serde_json::json;
use serde_json::Value;

/// The line is not JSON.
const PARSE_ERROR: i32 = -32700;
/// The JSON is not a message this connection accepts.
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
/// ACP: the user has to sign in before the request can be served.
const AUTH_REQUIRED: i32 = -32000;
/// ACP: the request names something that does not exist.
const RESOURCE_NOT_FOUND: i32 = -32002;

/// The error half of a JSON-RPC response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RpcError {
    pub(super) code: i32,
    pub(super) message: String,
}

impl RpcError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(super) fn parse_error(message: impl Into<String>) -> Self {
        Self::new(PARSE_ERROR, message)
    }

    pub(super) fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(INVALID_REQUEST, message)
    }

    pub(super) fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("unknown method {method:?}"))
    }

    pub(super) fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    pub(super) fn auth_required(message: impl Into<String>) -> Self {
        Self::new(AUTH_REQUIRED, message)
    }

    pub(super) fn not_found(message: impl Into<String>) -> Self {
        Self::new(RESOURCE_NOT_FOUND, message)
    }
}

/// One message from the client.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Incoming {
    /// Expects a response carrying the same `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// Expects no response.
    Notification { method: String, params: Value },
    /// The client's answer to a request this side sent.
    Response,
}

/// Read one line as a JSON-RPC message.
///
/// # Errors
/// A parse error when the line is not JSON, and an invalid request when the
/// JSON is not a single JSON-RPC 2.0 message.
pub(super) fn parse(line: &str) -> Result<Incoming, RpcError> {
    let message: Value =
        serde_json::from_str(line).map_err(|error| RpcError::parse_error(error.to_string()))?;
    let Value::Object(mut fields) = message else {
        return Err(RpcError::invalid_request("a message is one JSON object"));
    };
    if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RpcError::invalid_request("`jsonrpc` must be \"2.0\""));
    }
    let params = fields.remove("params").unwrap_or(Value::Null);
    let method = match fields.remove("method") {
        Some(Value::String(method)) => method,
        Some(_) => return Err(RpcError::invalid_request("`method` must be a string")),
        None if fields.contains_key("result") || fields.contains_key("error") => {
            return Ok(Incoming::Response);
        }
        None => return Err(RpcError::invalid_request("a message needs a `method`")),
    };
    match fields.remove("id") {
        Some(id @ (Value::String(_) | Value::Number(_) | Value::Null)) => {
            Ok(Incoming::Request { id, method, params })
        }
        Some(_) => Err(RpcError::invalid_request(
            "`id` must be a string, a number or null",
        )),
        None => Ok(Incoming::Notification { method, params }),
    }
}

/// Read a request's `params` as `T`.
///
/// # Errors
/// Invalid params, with the reason, when they do not have `T`'s shape.
pub(super) fn params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|error| RpcError::invalid_params(error.to_string()))
}

/// The response line for the request `id`, without its line break.
pub(super) fn response(id: &Value, result: Result<Value, RpcError>) -> String {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(RpcError { code, message }) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }),
    }
    .to_string()
}

/// The line of a notification to the client, without its line break.
pub(super) fn notification(method: &str, params: &Value) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_a_request_a_notification_or_a_response() {
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{"a":1}}"#),
            Ok(Incoming::Request {
                id: json!(7),
                method: "initialize".to_owned(),
                params: json!({"a": 1}),
            })
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","method":"session/cancel"}"#),
            Ok(Incoming::Notification {
                method: "session/cancel".to_owned(),
                params: Value::Null,
            })
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":"a","result":{}}"#),
            Ok(Incoming::Response)
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":"a","error":{"code":1,"message":"no"}}"#),
            Ok(Incoming::Response)
        );
    }

    #[test]
    fn a_line_that_is_not_a_message_is_refused() {
        let code = |line: &str| parse(line).unwrap_err().code;
        assert_eq!(code("{not json"), PARSE_ERROR);
        assert_eq!(code("[]"), INVALID_REQUEST);
        assert_eq!(code(r#"{"id":1,"method":"initialize"}"#), INVALID_REQUEST);
        assert_eq!(code(r#"{"jsonrpc":"2.0","id":1}"#), INVALID_REQUEST);
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":1,"method":5}"#),
            INVALID_REQUEST
        );
        for id in ["true", "[1]", r#"{"a":1}"#] {
            let line = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize"}}"#);
            assert_eq!(code(&line), INVALID_REQUEST, "{id}");
        }
    }

    #[test]
    fn a_response_carries_the_request_id() {
        let ok: Value = serde_json::from_str(&response(&json!("a"), Ok(json!({})))).unwrap();
        assert_eq!(ok, json!({"jsonrpc": "2.0", "id": "a", "result": {}}));
        let failed = response(&Value::Null, Err(RpcError::method_not_found("x")));
        let failed: Value = serde_json::from_str(&failed).unwrap();
        assert_eq!(failed["id"], Value::Null);
        assert_eq!(failed["error"]["code"], METHOD_NOT_FOUND);
        assert!(!failed.as_object().unwrap().contains_key("result"));
    }
}
