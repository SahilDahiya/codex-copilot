use super::*;
use crate::endpoint::copilot_messages::prepare;
use futures::StreamExt;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn messages_tool_waits_for_success_and_keeps_namespace_and_usage() {
    let (body,tools)=prepare(&json!({"model": MODEL,"input":[
        {"type":"message","role":"developer","content":[{"type":"input_text","text":"Workspace rules"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Read it"}]}
    ],"tools":[{"type":"namespace","name":"mcp","tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]}]})).unwrap();
    assert_eq!(body["tools"][0]["name"], "mcp__read");
    assert_eq!(
        body["messages"][0]["content"],
        json!([{"type":"text","text":"Read it"}])
    );
    let frames = [
        json!({"type":"message_start","message":{"id":"msg_test","usage":{"input_tokens":3,"cache_read_input_tokens":4,"cache_creation_input_tokens":5}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"mcp__read","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"key\":"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"1}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":6},"copilot_usage":{"total_nano_aiu":1234}}),
        json!({"type":"message_stop"}),
    ];
    for length in [5, frames.len()] {
        let bytes = frames[..length]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>();
        let response = StreamResponse {
            status: http::StatusCode::OK,
            headers: Default::default(),
            bytes: Box::pin(futures::stream::once(async { Ok(bytes.into()) })),
        };
        let mut stream = spawn(response, Duration::from_secs(2), tools.clone());
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ResponseEvent::Created { .. }
        ));
        if length < frames.len() {
            assert!(stream.next().await.unwrap().is_err());
        } else {
            let ResponseEvent::OutputItemDone(item) = stream.next().await.unwrap().unwrap() else {
                panic!("missing call")
            };
            let value = serde_json::to_value(item).unwrap();
            assert_eq!(value["namespace"], "mcp");
            assert_eq!(value["arguments"], "{\"key\":1}");
            let (next,_)=prepare(&json!({"input":[value,{"type":"function_call_output","call_id":"toolu_1","output":"ok"}]})).unwrap();
            assert_eq!(
                next["messages"][1]["content"][0],
                json!({"type":"tool_result","tool_use_id":"toolu_1","content":"ok"})
            );
            let ResponseEvent::Completed {
                token_usage,
                usage_metadata,
                ..
            } = stream.next().await.unwrap().unwrap()
            else {
                panic!("missing usage")
            };
            assert_eq!(
                token_usage.unwrap(),
                TokenUsage {
                    input_tokens: 12,
                    cached_input_tokens: 4,
                    cache_write_input_tokens: 5,
                    output_tokens: 6,
                    total_tokens: 18,
                    ..Default::default()
                }
            );
            assert_eq!(
                usage_metadata.unwrap().metadata.unwrap()["copilot_total_nano_aiu"],
                1234
            );
        }
        assert!(stream.next().await.is_none());
    }
}
