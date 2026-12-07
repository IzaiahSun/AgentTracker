//! Google Antigravity (IDE and `agy` CLI): one SQLite database per conversation
//! in `~/.gemini/antigravity/conversations/<id>.db` (`$ANTIGRAVITY_DIR`).
//!
//! Each `gen_metadata` row is one model generation, a protobuf message whose
//! field 1 holds the model (`19`, display name `21`), string key/values (`20`)
//! and usage (`4`), laid out like Windsurf's `ModelUsageStats`: 2 input,
//! 3 output (thinking + response), 4 cache write, 5 cache read, 9 thinking.
//! Generations carry no time; it comes from the `steps` row named by their
//! `last_step_index` (step metadata field 1 is a Timestamp). The workspace is
//! in `conversation_summaries.db`. Older conversations saved as encrypted
//! `.pb` files cannot be read.

use super::{find_files, has_table, home, open_sqlite, status, FileCache};
use crate::model::{Event, SourceStatus, Tokens};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const AGENT: &str = "Antigravity";

fn roots() -> Vec<PathBuf> {
    super::roots("ANTIGRAVITY_DIR", vec![home().join(".gemini/antigravity")])
}

pub fn collect(cache: &FileCache) -> (Vec<Event>, SourceStatus) {
    let roots = roots();
    let dirs: Vec<PathBuf> = roots.iter().map(|r| r.join("conversations")).filter(|d| d.is_dir()).collect();
    let files = find_files(&dirs, |n| n.ends_with(".db"));
    let (events, errors) = cache.parse_all(&files, parse_file);
    let n = events.len();
    (events, status(AGENT, &roots, n, errors))
}

// ---------- minimal protobuf reader ----------

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let c = *b.get(*i)?;
        *i += 1;
        v |= u64::from(c & 0x7f) << shift;
        if c < 0x80 {
            return Some(v);
        }
    }
    None
}

/// Top-level fields of a protobuf message; stops at the first malformed byte.
fn fields(b: &[u8]) -> Vec<(u64, Field<'_>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let Some(key) = varint(b, &mut i) else { break };
        let field = match key & 7 {
            0 => match varint(b, &mut i) {
                Some(v) => Field::Varint(v),
                None => break,
            },
            1 => {
                i += 8;
                continue;
            }
            5 => {
                i += 4;
                continue;
            }
            2 => {
                let Some(len) = varint(b, &mut i) else { break };
                let end = i.saturating_add(len as usize);
                let Some(s) = b.get(i..end) else { break };
                i = end;
                Field::Bytes(s)
            }
            _ => break,
        };
        out.push((key >> 3, field));
    }
    out
}

fn msg<'a>(b: &'a [u8], num: u64) -> Option<&'a [u8]> {
    fields(b).into_iter().find_map(|(n, f)| match f {
        Field::Bytes(s) if n == num => Some(s),
        _ => None,
    })
}

fn int(b: &[u8], num: u64) -> u64 {
    fields(b)
        .into_iter()
        .find_map(|(n, f)| match f {
            Field::Varint(v) if n == num => Some(v),
            _ => None,
        })
        .unwrap_or(0)
}

fn text(b: &[u8], num: u64) -> Option<String> {
    msg(b, num).and_then(|s| std::str::from_utf8(s).ok()).map(str::to_string)
}

// ---------- conversation database ----------

/// Step index -> creation time (ms).
fn step_times(conn: &rusqlite::Connection) -> HashMap<i64, i64> {
    let mut out = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT idx, metadata FROM steps") else { return out };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))) else {
        return out;
    };
    for (idx, meta) in rows.flatten() {
        let secs = meta.as_deref().and_then(|m| msg(m, 1)).map(|ts| int(ts, 1)).unwrap_or(0);
        if secs > 0 {
            out.insert(idx, secs as i64 * 1000);
        }
    }
    out
}

/// (workspace path, last-modified ms) for a conversation from the summaries db.
fn summary(root: &Path, id: &str) -> (Option<String>, Option<i64>) {
    let Ok(conn) = open_sqlite(&root.join("conversation_summaries.db")) else { return (None, None) };
    let row = conn.query_row(
        "SELECT workspace_uris, CAST(strftime('%s', substr(last_modified_time, 1, 19)) AS INTEGER)
         FROM conversation_summaries WHERE conversation_id = ?1",
        [id],
        |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?)),
    );
    let Ok((uris, modified)) = row else { return (None, None) };
    let workspace = uris
        .and_then(|u| serde_json::from_str::<Vec<String>>(&u).ok())
        .and_then(|v| v.into_iter().next())
        .map(|u| percent_decode(u.strip_prefix("file://").unwrap_or(&u)));
    (workspace, modified.map(|s| s * 1000))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_file(path: &Path) -> Result<Vec<Event>, String> {
    let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
    let conn = open_sqlite(path)?;
    if !has_table(&conn, "gen_metadata") {
        return Ok(Vec::new());
    }
    let times = step_times(&conn);
    let root = path.parent().and_then(Path::parent).unwrap_or(path);
    let (workspace, modified) = summary(root, &id);

    let mut stmt = conn.prepare("SELECT idx, data FROM gen_metadata").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?)))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut last_ts = None;
    for (idx, data) in rows.flatten() {
        let Some(gen) = data.as_deref().and_then(|d| msg(d, 1)) else { continue };
        let Some(usage) = msg(gen, 4) else { continue };
        let thinking = int(usage, 9);
        let tokens = Tokens {
            input: int(usage, 2),
            output: int(usage, 3),
            cache_read: int(usage, 5),
            cache_write: int(usage, 4),
            reasoning: thinking,
        };
        if tokens.is_zero() {
            continue;
        }
        let mut meta = HashMap::new();
        for (n, f) in fields(gen) {
            if let (20, Field::Bytes(kv)) = (n, f) {
                if let (Some(k), Some(v)) = (text(kv, 1), text(kv, 2)) {
                    meta.insert(k, v);
                }
            }
        }
        let step: Option<i64> = meta.get("last_step_index").and_then(|s| s.parse().ok());
        // Fall back to the previous generation's time, then the conversation's.
        let Some(ts) = step.and_then(|s| times.get(&s).copied()).or(last_ts).or(modified) else { continue };
        last_ts = Some(ts);
        let model = text(gen, 19)
            .filter(|m| !m.is_empty())
            .or_else(|| text(gen, 21))
            .unwrap_or_else(|| "unknown".into());
        let request = meta.get("request_id").cloned().unwrap_or_else(|| idx.to_string());
        out.push(Event {
            key: Some(format!("antigravity:{id}:{request}")),
            requests: 1,
            ts_ms: ts,
            agent: AGENT,
            model,
            cwd: workspace.clone(),
            tokens,
        });
    }
    Ok(out)
}
