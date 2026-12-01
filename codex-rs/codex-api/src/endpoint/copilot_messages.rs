//! Translate a Codex turn to the GitHub Copilot Messages endpoint.
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;

pub(super) const MODEL: &str = "claude-opus-5.5";

#[derive(Clone)]
pub(super) struct Tool {
    name: String,
    namespace: Option<String>,
    custom: bool,
}

pub(super) type Tools = HashMap<String, Tool>;

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| format!("missing Messages field {key}").into())
}

fn wire_name(name: &str, namespace: Option<&str>) -> String {
    namespace.map_or_else(|| name.to_owned(), |ns| format!("{ns}__{name}"))
}

fn definitions(
    specs: &[Value],
    namespace: Option<&str>,
    tools: &mut Tools,
    defs: &mut Vec<Value>,
) -> Result<()> {
    for spec in specs {
        match spec["type"].as_str() {
            Some("namespace") => definitions(
                spec["tools"].as_array().ok_or("namespace tools")?,
                Some(field(spec, "name")?),
                tools,
                defs,
            )?,
            Some(kind @ ("function" | "custom")) => {
                let name = field(spec, "name")?;
                let wire = wire_name(name, namespace);
                if !(wire.len() <= 128
                    && wire
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')))
                {
                    return Err(format!("unsupported Messages tool name {wire}").into());
                }
                let custom = kind == "custom";
                if tools
                    .insert(
                        wire.clone(),
                        Tool {
                            name: name.into(),
                            namespace: namespace.map(str::to_owned),
                            custom,
                        },
                    )
                    .is_some()
                {
                    return Err(format!("ambiguous tool {wire}").into());
                }
                let schema = if custom {
                    json!({"type":"object","properties":{"input":{"type":"string"}},"required":["input"]})
                } else {
                    spec["parameters"].clone()
                };
                defs.push(json!({"name":wire,"description":spec["description"].as_str().unwrap_or(""),"input_schema":schema}));
            }
            // Hosted Responses tools are not available through Messages.
            _ => {}
        }
    }
    Ok(())
}

fn blocks(content: &Value) -> Result<Value> {
    if content.is_string() {
        return Ok(content.clone());
    }
    let mut blocks = Vec::new();
    for part in content.as_array().ok_or("expected message content")? {
        match field(part, "type")? {
            "input_text" | "output_text" => {
                blocks.push(json!({"type":"text","text":field(part,"text")?}))
            }
            "input_image" => {
                let url = field(part, "image_url")?;
                let (media, data) = url
                    .strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                    .ok_or("Messages requires inline images")?;
                blocks.push(json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}));
            }
            kind => return Err(format!("unsupported Messages content: {kind}").into()),
        }
    }
    Ok(Value::Array(blocks))
}

pub(super) fn prepare(request: &Value) -> Result<(Value, Tools)> {
    let mut tools = Tools::new();
    let mut defs = Vec::new();
    definitions(
        request["tools"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
        None,
        &mut tools,
        &mut defs,
    )?;
    let mut messages = Vec::new();
    let mut system = request["instructions"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    for item in request["input"].as_array().ok_or("missing input")? {
        let (role, content) = match field(item, "type")? {
            "message" => {
                let role = field(item, "role")?;
                let content = blocks(&item["content"])?;
                if matches!(role, "developer" | "system") {
                    for part in content.as_array().ok_or("system content")? {
                        system.push('\n');
                        system.push_str(field(part, "text")?);
                    }
                    continue;
                }
                (role, content)
            }
            kind @ ("function_call" | "custom_tool_call") => {
                let input = if kind == "function_call" {
                    serde_json::from_str(field(item, "arguments")?)?
                } else {
                    json!({"input":field(item,"input")?})
                };
                (
                    "assistant",
                    json!([{"type":"tool_use","id":field(item,"call_id")?,"name":wire_name(field(item,"name")?,item["namespace"].as_str()),"input":input}]),
                )
            }
            "function_call_output" | "custom_tool_call_output" => (
                "user",
                json!([{"type":"tool_result","tool_use_id":field(item,"call_id")?,"content":blocks(&item["output"])?}]),
            ),
            "reasoning" => continue, // Encrypted reasoning from a GPT turn is provider-specific.
            kind => return Err(format!("cannot replay {kind} in a Messages conversation").into()),
        };
        messages.push(json!({"role":role,"content":content}));
    }
    let mut body = json!({"model":MODEL,"max_tokens":16384,"stream":true,"system":system,"messages":messages,"tools":defs});
    if let Some(effort) = request.pointer("/reasoning/effort").and_then(Value::as_str) {
        body["output_config"] = json!({"effort":effort});
    }
    if let Some(format) = request.pointer("/text/format")
        && format["type"] == "json_schema"
    {
        body["output_config"]["format"] = json!({"type":"json_schema","schema":format["schema"]});
    }
    Ok((body, tools))
}

impl Tool {
    pub(super) fn call(&self, id: &str, input: &Value) -> Result<Value> {
        Ok(if self.custom {
            json!({"type":"custom_tool_call","name":self.name,"namespace":self.namespace,"call_id":id,"input":field(input,"input")?})
        } else {
            json!({"type":"function_call","name":self.name,"namespace":self.namespace,"call_id":id,"arguments":serde_json::to_string(input)?})
        })
    }
}
