use serde::Serialize;

pub struct Track;

pub fn encode() -> String {
    serde_json::json!({}).to_string()
}
