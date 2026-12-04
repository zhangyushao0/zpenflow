//! Reader for input traces written by `penflow_server::trace`.

use std::path::Path;

use penflow_server::trace::TraceHeader;
use serde_json::Value;

/// One recorded inbound frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceFrame {
    pub t_us: u64,
    pub msg_id: u8,
    pub payload: Vec<u8>,
}

/// A whole trace.
#[derive(Clone, Debug)]
pub struct Trace {
    pub header: TraceHeader,
    pub frames: Vec<TraceFrame>,
}

pub fn load(path: &Path) -> Result<Trace, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text)
}

pub fn parse(text: &str) -> Result<Trace, String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let head: Value = serde_json::from_str(lines.next().ok_or("empty trace")?)
        .map_err(|e| format!("header: {e}"))?;
    if head.get("penflow_trace").and_then(Value::as_u64) != Some(1) {
        return Err("not a penflow_trace v1 file".into());
    }
    let nums = |key: &str| -> Result<Vec<i64>, String> {
        head.get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("header missing '{key}'"))?
            .iter()
            .map(|v| {
                v.as_i64()
                    .ok_or_else(|| format!("header '{key}' not numeric"))
            })
            .collect()
    };
    let (t, g, v) = (nums("tablet")?, nums("target")?, nums("vscreen")?);
    if t.len() != 2 || g.len() != 5 || v.len() != 4 {
        return Err("header arrays have wrong length".into());
    }
    let header = TraceHeader {
        tablet: (t[0] as u16, t[1] as u16),
        target: (
            g[0] as i32,
            g[1] as i32,
            g[2] as u32,
            g[3] as u32,
            g[4] as u32,
        ),
        vscreen: (v[0] as i32, v[1] as i32, v[2] as u32, v[3] as u32),
        client_protocol: head.get("client").and_then(Value::as_u64).map(|c| c as u8),
    };
    let mut frames = Vec::new();
    for (i, line) in lines.enumerate() {
        let o: Value = serde_json::from_str(line).map_err(|e| format!("line {}: {e}", i + 2))?;
        let hex = o.get("hex").and_then(Value::as_str).unwrap_or("");
        if hex.len() % 2 != 0 {
            return Err(format!("line {}: odd hex length", i + 2));
        }
        let payload = (0..hex.len())
            .step_by(2)
            .map(|j| u8::from_str_radix(&hex[j..j + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .map_err(|e| format!("line {}: {e}", i + 2))?;
        frames.push(TraceFrame {
            t_us: o.get("t_us").and_then(Value::as_u64).unwrap_or(0),
            msg_id: o
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("line {}: missing id", i + 2))? as u8,
            payload,
        });
    }
    Ok(Trace { header, frames })
}
