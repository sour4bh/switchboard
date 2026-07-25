use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

const HASH_LEN: usize = 8;

/// Identifier for a cacheable prefix lineage: a short hex digest of
/// model + sorted tool names + concatenated system text. Two requests with the
/// same prefix identity hash equal; a different model, tool set, or system text
/// hashes differently. Tool ordering does not matter.
///
/// Serializes transparently as the hex string (serde newtype).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct LineageId(String);

impl LineageId {
    pub fn from_request_body(body: &Value) -> LineageId {
        let model = body.get("model").and_then(Value::as_str).unwrap_or("");
        let mut tool_names: Vec<&str> = body
            .get("tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|t| t.get("name").and_then(Value::as_str).unwrap_or(""))
                    .collect()
            })
            .unwrap_or_default();
        tool_names.sort_unstable();
        let system = system_text(body.get("system"));

        // Mirror thermos: hash json([model, tool_names, system_text]). The exact hex
        // differs from thermos (Python json.dumps adds spaces after separators); only
        // self-consistency matters.
        let identity = serde_json::to_string(&(model, &tool_names, &system))
            .expect("serializing lineage identity cannot fail");
        let digest = Sha256::digest(identity.as_bytes());
        LineageId(hex::encode(&digest[..])[..HASH_LEN].to_string())
    }

    /// The empty lineage id, used for session_end when no main lineage exists.
    pub fn empty() -> LineageId {
        LineageId(String::new())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Extract the session_id embedded in metadata.user_id (a JSON string holding
/// {"session_id": ...}). Returns None if absent or unparseable at any layer.
pub fn extract_session_id(body: &Value) -> Option<String> {
    let user_id = body.get("metadata")?.get("user_id")?.as_str()?;
    let decoded: Value = serde_json::from_str(user_id).ok()?;
    decoded.get("session_id")?.as_str().map(str::to_string)
}

/// Flatten the `system` field to a single string: a bare string is itself; a list
/// of blocks concatenates their `text`; anything else (including absent/null) is empty.
fn system_text(system: Option<&Value>) -> String {
    match system {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn same_prefix_hashes_equal_regardless_of_tool_order() {
        let a = json!({
            "model": "claude-sonnet-5",
            "tools": [{"name": "Read"}, {"name": "Bash"}],
            "system": "you are helpful",
        });
        let b = json!({
            "model": "claude-sonnet-5",
            "tools": [{"name": "Bash"}, {"name": "Read"}],
            "system": "you are helpful",
        });
        assert_eq!(
            LineageId::from_request_body(&a),
            LineageId::from_request_body(&b)
        );
    }

    #[test]
    fn different_model_or_system_hashes_differ() {
        let base = json!({"model": "claude-sonnet-5", "tools": [], "system": "x"});
        let other_model = json!({"model": "claude-opus-4-8", "tools": [], "system": "x"});
        let other_sys = json!({"model": "claude-sonnet-5", "tools": [], "system": "y"});
        assert_ne!(
            LineageId::from_request_body(&base),
            LineageId::from_request_body(&other_model)
        );
        assert_ne!(
            LineageId::from_request_body(&base),
            LineageId::from_request_body(&other_sys)
        );
    }

    #[test]
    fn system_as_block_list_is_concatenated() {
        let string_form = json!({"model": "m", "system": "abcdef"});
        let block_form = json!({
            "model": "m",
            "system": [{"type": "text", "text": "abc"}, {"type": "text", "text": "def"}],
        });
        assert_eq!(
            LineageId::from_request_body(&string_form),
            LineageId::from_request_body(&block_form)
        );
    }

    #[test]
    fn lineage_id_is_eight_hex_chars() {
        let id = LineageId::from_request_body(&json!({"model": "m"}));
        assert_eq!(id.as_str().len(), 8);
        assert!(id.as_str().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn session_id_extracted_from_nested_json_string() {
        let body = json!({
            "metadata": {"user_id": "{\"session_id\": \"abc-123\", \"other\": 1}"},
        });
        assert_eq!(extract_session_id(&body).as_deref(), Some("abc-123"));
    }

    #[test]
    fn session_id_none_on_any_missing_or_malformed_layer() {
        assert_eq!(extract_session_id(&json!({})), None);
        assert_eq!(extract_session_id(&json!({"metadata": {}})), None);
        assert_eq!(
            extract_session_id(&json!({"metadata": {"user_id": 5}})),
            None
        );
        assert_eq!(
            extract_session_id(&json!({"metadata": {"user_id": "not json"}})),
            None
        );
        assert_eq!(
            extract_session_id(&json!({"metadata": {"user_id": "{\"no_session\": 1}"}})),
            None
        );
    }

    #[test]
    fn lineage_id_serializes_as_bare_string() {
        let id = LineageId::from_request_body(&json!({"model": "m"}));
        let s = serde_json::to_string(&id).unwrap();
        assert_eq!(s, format!("\"{}\"", id.as_str()));
    }
}
