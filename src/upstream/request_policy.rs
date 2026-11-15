use serde_json::{Map, Value};

fn object<'a>(
    value: &'a Value,
    allowed: &[&str],
    path: &str,
) -> Result<&'a Map<String, Value>, String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("{path} must be an object"))?;
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!(
            "{path}.{key} is not allowed in an upstream request"
        ));
    }
    Ok(map)
}

fn array<'a>(value: &'a Value, path: &str) -> Result<&'a Vec<Value>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("{path} must be an array"))
}

fn content(value: &Value, path: &str) -> Result<(), String> {
    let map = object(value, &["role", "parts"], path)?;
    if let Some(role) = map.get("role") {
        if !matches!(role.as_str(), Some("user" | "model")) {
            return Err(format!("{path}.role must be user or model"));
        }
    }
    for part in array(&value["parts"], &format!("{path}.parts"))? {
        object(
            part,
            &[
                "text",
                "thought",
                "thoughtSignature",
                "inlineData",
                "functionCall",
                "functionResponse",
            ],
            "part",
        )?;
        for key in ["text", "thoughtSignature"] {
            if part.get(key).is_some_and(|v| !v.is_string()) {
                return Err(format!("part.{key} must be a string"));
            }
        }
        if part.get("thought").is_some_and(|v| !v.is_boolean()) {
            return Err("part.thought must be a boolean".into());
        }
        if let Some(data) = part.get("inlineData") {
            object(data, &["mimeType", "data"], "inlineData")?;
            if !data["mimeType"].is_string() || !data["data"].is_string() {
                return Err("inlineData requires string mimeType and data".into());
            }
        }
        for (key, payload) in [("functionCall", "args"), ("functionResponse", "response")] {
            if let Some(function) = part.get(key) {
                object(function, &["id", "name", payload], key)?;
                if !function["name"].is_string() || !function[payload].is_object() {
                    return Err(format!("{key} requires a name and object {payload}"));
                }
                if function.get("id").is_some_and(|v| !v.is_string()) {
                    return Err(format!("{key}.id must be a string"));
                }
                // Tool arguments and results are opaque application data, not API controls.
            }
        }
    }
    Ok(())
}

fn schema(value: &Value) -> Result<(), String> {
    object(
        value,
        &[
            "type",
            "description",
            "properties",
            "required",
            "items",
            "enum",
            "format",
            "default",
            "examples",
            "minimum",
            "maximum",
            "minItems",
            "maxItems",
            "minLength",
            "maxLength",
            "pattern",
            "nullable",
            "propertyOrdering",
        ],
        "schema",
    )?;
    if let Some(properties) = value.get("properties") {
        let properties = properties
            .as_object()
            .ok_or("schema.properties must be an object")?;
        for property in properties.values() {
            schema(property)?;
        }
    }
    if let Some(items) = value.get("items") {
        schema(items)?;
    }
    Ok(())
}

/// Fail closed at protocol boundaries without recursively filtering application payloads.
pub fn validate_openai_upstream_body(body: &Value) -> Result<(), String> {
    object(
        body,
        &[
            "project",
            "model",
            "userAgent",
            "requestId",
            "requestType",
            "enabledCreditTypes",
            "request",
        ],
        "body",
    )?;
    for key in ["project", "model", "userAgent", "requestId", "requestType"] {
        if !body[key].is_string() {
            return Err(format!("body.{key} must be a string"));
        }
    }
    if let Some(credits) = body.get("enabledCreditTypes") {
        if array(credits, "enabledCreditTypes")?
            .iter()
            .any(|v| v.as_str() != Some("GOOGLE_ONE_AI"))
        {
            return Err("Unsupported enabledCreditTypes".into());
        }
    }
    let request = &body["request"];
    object(
        request,
        &[
            "contents",
            "systemInstruction",
            "generationConfig",
            "sessionId",
            "safetySettings",
            "tools",
            "toolConfig",
        ],
        "request",
    )?;
    if !request["sessionId"].is_string() {
        return Err("request.sessionId must be a string".into());
    }
    for item in array(&request["contents"], "request.contents")? {
        content(item, "content")?;
    }
    if let Some(instruction) = request.get("systemInstruction") {
        content(instruction, "systemInstruction")?;
    }
    let generation = &request["generationConfig"];
    object(
        generation,
        &[
            "maxOutputTokens",
            "stopSequences",
            "temperature",
            "topP",
            "topK",
            "candidateCount",
            "thinkingConfig",
        ],
        "generationConfig",
    )?;
    for key in ["maxOutputTokens", "candidateCount", "topK"] {
        if generation
            .get(key)
            .is_some_and(|v| v.as_u64().map_or(true, |n| n == 0))
        {
            return Err(format!("generationConfig.{key} must be a positive integer"));
        }
    }
    for key in ["temperature", "topP"] {
        if generation.get(key).is_some_and(|v| !v.is_number()) {
            return Err(format!("generationConfig.{key} must be a number"));
        }
    }
    if let Some(stops) = generation.get("stopSequences") {
        if array(stops, "stopSequences")?
            .iter()
            .any(|stop| !stop.is_string())
        {
            return Err("stopSequences must contain strings".into());
        }
    }
    if let Some(thinking) = generation.get("thinkingConfig") {
        object(
            thinking,
            &["includeThoughts", "thinkingLevel", "thinkingBudget"],
            "thinkingConfig",
        )?;
        if thinking
            .get("thinkingLevel")
            .is_some_and(|v| !v.is_string() && !v.is_number())
        {
            return Err("thinkingLevel must be a string or number".into());
        }
        if thinking
            .get("includeThoughts")
            .is_some_and(|v| !v.is_boolean())
            || thinking
                .get("thinkingBudget")
                .is_some_and(|v| v.as_i64().is_none())
        {
            return Err("Invalid includeThoughts or thinkingBudget type".into());
        }
    }
    if let Some(settings) = request.get("safetySettings") {
        for setting in array(settings, "safetySettings")? {
            object(setting, &["category", "threshold"], "safetySetting")?;
            if !setting["category"].is_string() || !setting["threshold"].is_string() {
                return Err("safetySetting requires string category and threshold".into());
            }
        }
    }
    if let Some(tools) = request.get("tools") {
        for tool in array(tools, "tools")? {
            object(tool, &["functionDeclarations"], "tool")?;
            for declaration in array(&tool["functionDeclarations"], "functionDeclarations")? {
                object(
                    declaration,
                    &["name", "description", "parameters"],
                    "functionDeclaration",
                )?;
                if !declaration["name"].is_string() || !declaration["description"].is_string() {
                    return Err("functionDeclaration requires string name and description".into());
                }
                schema(&declaration["parameters"])?;
            }
        }
    }
    if let Some(config) = request.get("toolConfig") {
        object(config, &["functionCallingConfig"], "toolConfig")?;
        object(
            &config["functionCallingConfig"],
            &["mode", "allowedFunctionNames"],
            "functionCallingConfig",
        )?;
        let calling = &config["functionCallingConfig"];
        if !matches!(
            calling["mode"].as_str(),
            Some("AUTO" | "ANY" | "NONE" | "VALIDATED")
        ) {
            return Err("Invalid function calling mode".into());
        }
        if let Some(names) = calling.get("allowedFunctionNames") {
            if array(names, "allowedFunctionNames")?
                .iter()
                .any(|name| !name.is_string())
            {
                return Err("allowedFunctionNames must contain strings".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::transform::transform_to_google_body;
    use serde_json::json;

    fn body() -> Value {
        transform_to_google_body(
            &json!({"model": "gemini-4-argon", "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "tool_calls": [{"id": "call_1", "function": {
                    "name": "lookup", "arguments": {"labels": {"secret": true}, "request": {"debug": true}}
                }}]},
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"project\":\"result\",\"metadata\":{\"debug\":true}}"}
            ], "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {
                "type": "object", "properties": {"labels": {"type": "string"}, "request": {"type": "object"}}
            }}}]}),
            "project",
            false,
            "session",
            false,
        )
    }

    #[test]
    fn rejects_unknown_controls_at_each_protocol_boundary() {
        for pointer in [
            "",
            "/request",
            "/request/generationConfig",
            "/request/generationConfig/thinkingConfig",
            "/request/contents/0",
            "/request/contents/0/parts/0",
            "/request/contents/1/parts/0/functionCall",
            "/request/tools/0",
            "/request/tools/0/functionDeclarations/0",
            "/request/tools/0/functionDeclarations/0/parameters",
        ] {
            let mut request = body();
            request
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("unexpectedControl".into(), json!(true));
            assert!(
                validate_openai_upstream_body(&request)
                    .unwrap_err()
                    .contains("unexpectedControl"),
                "{pointer}"
            );
        }
    }

    #[test]
    fn preserves_opaque_tool_data_and_schema_property_names() {
        let request = body();
        let original = request.clone();
        validate_openai_upstream_body(&request).unwrap();
        assert_eq!(request, original);
        assert_eq!(
            request["request"]["contents"][1]["parts"][0]["functionCall"]["args"]["labels"]
                ["secret"],
            true
        );
        assert_eq!(
            request["request"]["contents"][2]["parts"][0]["functionResponse"]["response"]
                ["metadata"]["debug"],
            true
        );
    }
}
