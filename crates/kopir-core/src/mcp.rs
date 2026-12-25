//! MCP-сервер на stdio (`kopir --mcp`): тонкая прослойка между ИИ-клиентом и запущенным
//! приложением. Сам в сеть не ходит, всё делает через `control`.
//!
//! Имена инструментов и `INSTRUCTIONS` попадают в контекст каждой сессии ИИ, описания — при
//! использовании. Поэтому инструментов два, а тексты короткие и на английском: он дешевле в токенах.

use crate::control::{self, Request, SendRequest};
use crate::Result;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::Path;

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const INSTRUCTIONS: &str = "Kopir (Көпір) sends files, folders, text and links to the user's other computers on the local network.";

fn tools() -> Value {
    json!([
        {
            "name": "devices",
            "description": "List the user's paired devices, whether each is online, and outgoing transfers still in progress.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "send",
            "description": "Send files, folders and/or text to one of the user's devices. File contents go directly, so pass paths and never read files into text. Waits up to 45 s; longer transfers finish on their own.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "Device name or id. Omit if only one is online." },
                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Absolute paths of files or folders." },
                    "text": { "type": "string", "description": "Text or a link." },
                    "open": { "type": "boolean", "description": "text is a single http(s) link: open it in that device's browser." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }
    ])
}

/// Читает запросы из stdin, пока клиент его не закроет.
pub fn run(data_dir: &Path) {
    let call = |r: Request| control::call(data_dir, &r);
    // Отправка может занять десятки секунд, остальные запросы её не ждут.
    std::thread::scope(|s| {
        for line in std::io::stdin().lock().split(b'\n') {
            let Ok(line) = line else { break };
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            s.spawn(move || {
                if let Some(reply) = handle(&line, call) {
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "{reply}").and_then(|_| out.flush());
                }
            });
        }
    });
}

fn error(id: Value, code: i32, message: impl Into<String>) -> Option<Value> {
    Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } }))
}

fn handle(line: &[u8], call: impl Fn(Request) -> Result<Value>) -> Option<Value> {
    let Ok(msg) = serde_json::from_slice::<Value>(line) else { return error(Value::Null, -32700, "parse error") };
    let Some(method) = msg["method"].as_str() else {
        // Ответ на запрос, которого мы не посылали, или мусор.
        return if msg.get("result").or(msg.get("error")).is_some() { None } else { error(Value::Null, -32600, "invalid request") };
    };
    let id = msg.get("id")?.clone(); // без id — уведомление, на него не отвечают
    let params = &msg["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            json!({
                "protocolVersion": VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "kopir", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let args = &params["arguments"];
            let req = match params["name"].as_str() {
                Some("devices") => Ok(Request::Devices),
                Some("send") => serde_json::from_value::<SendRequest>(if args.is_null() { json!({}) } else { args.clone() }).map(Request::Send),
                _ => return error(id, -32602, "unknown tool"),
            };
            // Ошибки инструмента — обычный результат с isError: так их видит модель.
            let (text, failed) = match req.map_err(|e| e.to_string()).and_then(|r| call(r).map_err(|e| e.to_string())) {
                Ok(v) => (v.to_string(), false),
                Err(e) => (e, true),
            };
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed })
        }
        _ => return error(id, -32601, format!("unknown method: {method}")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(v: Value) -> Option<Value> {
        handle(v.to_string().as_bytes(), |r| match r {
            Request::Devices => Ok(json!({ "devices": [] })),
            Request::Send(s) => crate::err(format!("to={:?} paths={} open={}", s.to, s.paths.len(), s.open)),
        })
    }

    #[test]
    fn handshake_and_listing() {
        let r = ask(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        let r = ask(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2099-01-01" } })).unwrap();
        assert_eq!(r["result"]["protocolVersion"], VERSIONS[0]);
        assert!(ask(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());
        let r = ask(json!({ "jsonrpc": "2.0", "id": "x", "method": "tools/list" })).unwrap();
        assert_eq!(r["id"], "x");
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn calls_and_errors() {
        let tool = |name: &str, args: Value| ask(json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": name, "arguments": args } })).unwrap();
        let r = tool("devices", json!({}));
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["content"][0]["text"], r#"{"devices":[]}"#);
        let r = tool("send", json!({ "to": "Ноутбук", "paths": ["a", "b"] }));
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], r#"to=Some("Ноутбук") paths=2 open=false"#);
        assert_eq!(tool("send", json!({ "paths": "не список" }))["result"]["isError"], true);
        assert_eq!(tool("format_disk", json!({}))["error"]["code"], -32602);
        assert_eq!(ask(json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" })).unwrap()["error"]["code"], -32601);
        assert_eq!(handle("не json".as_bytes(), |_| Ok(json!(0))).unwrap()["error"]["code"], -32700);
    }

    /// Это цена сервера для каждой сессии ИИ. Разрослось — значит, пора сокращать.
    #[test]
    fn stays_cheap_for_the_context() {
        assert!(INSTRUCTIONS.len() < 200);
        assert!(tools().to_string().len() < 1600, "{}", tools().to_string().len());
    }
}
