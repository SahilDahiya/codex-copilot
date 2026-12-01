use super::copilot_messages::MODEL;
use super::copilot_messages::Tools;
use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::error::ApiError;
use codex_client::StreamResponse;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;

pub(super) fn spawn(response: StreamResponse, idle: Duration, tools: Tools) -> ResponseStream {
    let upstream_request_id = response
        .headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let (tx, rx_event) = mpsc::channel(32);
    tokio::spawn(async move {
        let result = forward(response.bytes, idle, tools, &tx).await;

        if let Err(err) = result {
            let _ = tx.send(Err(ApiError::Stream(err.to_string()))).await;
        }
    });
    ResponseStream {
        rx_event,
        upstream_request_id,
    }
}

async fn forward(
    bytes: codex_http_client::ByteStream,
    idle: Duration,
    tools: Tools,
    tx: &mpsc::Sender<std::result::Result<ResponseEvent, ApiError>>,
) -> Result<()> {
    let (raw, mut frames) = mpsc::channel(8);
    codex_client::sse_stream(bytes, idle, raw);
    let mut id = None;
    let mut usage = json!({});
    let mut charge = None;
    let mut calls = Vec::new();
    let mut call_ids = std::collections::HashSet::new();
    let mut block = None;
    let mut buffer = String::new();
    let mut stop = None;
    loop {
        let frame = tokio::select! {
            ()=tx.closed()=>return Ok(()),
            frame=frames.recv()=>frame.ok_or("Messages stream closed before message_stop")??,
        };
        let e: Value = serde_json::from_str(&frame)?;
        match e["type"].as_str() {
            Some("message_start") => {
                id = Some(
                    e["message"]["id"]
                        .as_str()
                        .ok_or("missing message ID")?
                        .to_owned(),
                );
                usage = e["message"]["usage"].clone();
                tx.send(Ok(ResponseEvent::Created {
                    response_id: id.clone(),
                }))
                .await?;
            }
            Some("content_block_start") => {
                if block.is_some() {
                    return Err("overlapping content blocks".into());
                }
                block = Some(e["content_block"].clone());
                buffer.clear();
                if e["content_block"]["type"] == "text" {
                    buffer.push_str(e["content_block"]["text"].as_str().unwrap_or_default());
                    let item = text_item(id.as_deref(), &e["index"], &buffer)?;
                    tx.send(Ok(ResponseEvent::OutputItemAdded(item))).await?;
                }
            }
            Some("content_block_delta") => {
                let delta = &e["delta"];
                if let Some(text) = delta["text"].as_str() {
                    buffer.push_str(text);
                    tx.send(Ok(ResponseEvent::OutputTextDelta(text.into())))
                        .await?;
                } else if let Some(input) = delta["partial_json"].as_str() {
                    buffer.push_str(input);
                }
            }
            Some("content_block_stop") => {
                let b = block.take().ok_or("unexpected block stop")?;
                match b["type"].as_str() {
                    Some("text") => {
                        tx.send(Ok(ResponseEvent::OutputItemDone(text_item(
                            id.as_deref(),
                            &e["index"],
                            &buffer,
                        )?)))
                        .await?
                    }
                    Some("tool_use") => {
                        let tool = tools
                            .get(b["name"].as_str().ok_or("missing tool name")?)
                            .ok_or("unknown Messages tool")?;
                        let input = if buffer.is_empty() {
                            b["input"].clone()
                        } else {
                            serde_json::from_str(&buffer)?
                        };
                        let call_id = b["id"].as_str().ok_or("missing tool ID")?;
                        if !call_ids.insert(call_id.to_owned()) {
                            return Err("duplicate Messages tool ID".into());
                        }
                        calls.push(serde_json::from_value(tool.call(call_id, &input)?)?);
                    }
                    Some("thinking" | "redacted_thinking") => {}
                    kind => return Err(format!("unsupported Messages block {kind:?}").into()),
                }
            }
            Some("message_delta") => {
                stop = e["delta"]["stop_reason"].as_str().map(str::to_owned);
                if let Some(fields) = e["usage"].as_object() {
                    for (key, value) in fields {
                        usage[key] = value.clone();
                    }
                }
                charge = e
                    .pointer("/copilot_usage/total_nano_aiu")
                    .and_then(Value::as_i64);
            }
            Some("message_stop") => {
                if block.is_some()
                    || !matches!(
                        stop.as_deref(),
                        Some("end_turn" | "tool_use" | "stop_sequence")
                    )
                {
                    return Err(format!("incomplete Messages response ({stop:?})").into());
                }
                // Release executable items only after the upstream turn completed.
                for item in calls {
                    tx.send(Ok(ResponseEvent::OutputItemDone(item))).await?;
                }
                let read = usage["cache_read_input_tokens"].as_i64().unwrap_or(0);
                let write = usage["cache_creation_input_tokens"].as_i64().unwrap_or(0);
                let tokens = usage["input_tokens"]
                    .as_i64()
                    .zip(usage["output_tokens"].as_i64())
                    .map(|(uncached, output)| {
                        let input = uncached + read + write;
                        TokenUsage {
                            input_tokens: input,
                            cached_input_tokens: read,
                            cache_write_input_tokens: write,
                            output_tokens: output,
                            total_tokens: input + output,
                            ..Default::default()
                        }
                    });
                tx.send(Ok(ResponseEvent::Completed {
                    response_id: id.ok_or("missing message_start")?,
                    token_usage: tokens,
                    usage_metadata: Some(ResponseUsageMetadata {
                        amount: None,
                        metadata: Some(
                            json!({"copilot_model":MODEL,"copilot_total_nano_aiu":charge}),
                        ),
                    }),
                    end_turn: None,
                }))
                .await?;
                return Ok(());
            }
            Some("error") => {
                return Err(format!("Copilot Messages error: {}", e["error"]["message"]).into());
            }
            _ => {}
        }
    }
}

fn text_item(id: Option<&str>, index: &Value, text: &str) -> Result<ResponseItem> {
    let id = id.ok_or("missing message_start")?;
    Ok(serde_json::from_value(
        json!({"type":"message","id":format!("{id}_{index}"),"role":"assistant","content":[{"type":"output_text","text":text}]}),
    )?)
}

#[cfg(test)]
#[path = "copilot_messages_tests.rs"]
mod tests;
