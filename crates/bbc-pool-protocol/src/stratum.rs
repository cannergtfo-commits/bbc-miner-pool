//! Stratum-v1 JSON-RPC messages used by the pool server and miner.
//!
//! BBC has no extra-nonce field, so `mining.subscribe` returns a dummy extranonce of
//! size 0 and the pool assigns a nonce partition in `mining.notify`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One newline-delimited Stratum request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StratumRequest {
    /// Request id (`null` for notifications).
    pub id: Option<Value>,
    /// Method name.
    pub method: String,
    /// Positional params.
    #[serde(default)]
    pub params: Vec<Value>,
}

/// One newline-delimited Stratum response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StratumResponse {
    /// Echoed id.
    pub id: Option<Value>,
    /// Result payload.
    pub result: Option<Value>,
    /// Error payload.
    pub error: Option<Value>,
}

/// Job pushed with `mining.notify`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobNotify {
    /// Pool job id.
    pub job_id: String,
    /// Node template id (hex32).
    pub template: String,
    /// PoW pre-image (hex32).
    pub pow_preimage: String,
    /// Block height.
    pub height: u64,
    /// Network target (hex32 big-endian).
    pub target: String,
    /// First nonce the worker may search.
    pub nonce_start: u64,
    /// How many nonces the worker may search.
    pub nonce_count: u64,
    /// Drop previous jobs.
    pub clean_jobs: bool,
}

impl JobNotify {
    /// Stratum `mining.notify` params array.
    pub fn to_params(&self) -> Vec<Value> {
        vec![
            Value::String(self.job_id.clone()),
            Value::String(self.template.clone()),
            Value::String(self.pow_preimage.clone()),
            Value::from(self.height),
            Value::String(self.target.clone()),
            Value::String(self.nonce_start.to_string()),
            Value::String(self.nonce_count.to_string()),
            Value::Bool(self.clean_jobs),
        ]
    }

    /// Parse `mining.notify` params.
    pub fn from_params(params: &[Value]) -> Option<Self> {
        if params.len() < 8 {
            return None;
        }
        Some(Self {
            job_id: params[0].as_str()?.to_string(),
            template: params[1].as_str()?.to_string(),
            pow_preimage: params[2].as_str()?.to_string(),
            height: params[3].as_u64()?,
            target: params[4].as_str()?.to_string(),
            nonce_start: parse_u64(&params[5])?,
            nonce_count: parse_u64(&params[6])?,
            clean_jobs: params[7].as_bool()?,
        })
    }
}

fn parse_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok()
        }
        _ => None,
    }
}

/// Encode one JSON line.
pub fn encode_line(v: &impl Serialize) -> Result<String, serde_json::Error> {
    let mut s = serde_json::to_string(v)?;
    s.push('\n');
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_roundtrip() {
        let n = JobNotify {
            job_id: "1".into(),
            template: "aa".repeat(32),
            pow_preimage: "bb".repeat(32),
            height: 10,
            target: "cc".repeat(32),
            nonce_start: 1 << 40,
            nonce_count: 1 << 40,
            clean_jobs: true,
        };
        let parsed = JobNotify::from_params(&n.to_params()).unwrap();
        assert_eq!(parsed, n);
    }
}
