//! Metadata-only projection of an acknowledged DAP stop. The wire may send
//! arbitrary thread names or extensions; none of those enter this model.

use std::io;

use serde_json::Value;

use super::frame::invalid;

const MAX_THREADS: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct Pause {
    pub(super) generation: u64,
    pub(super) stopped_thread_id: i64,
    pub(super) all_threads_stopped: Option<bool>,
}

/// One bounded observation, not a roving handle to threads after a resume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PausedThreads {
    pub generation: u64,
    pub stopped_thread_id: i64,
    /// The stop event's assertion, or None if the adapter did not say.
    pub all_threads_stopped: Option<bool>,
    pub thread_ids: Vec<i64>,
}

pub(super) fn project(body: &Value, pause: Pause) -> io::Result<PausedThreads> {
    let rows = body
        .get("threads")
        .and_then(Value::as_array)
        .filter(|rows| (1..=MAX_THREADS).contains(&rows.len()))
        .ok_or_else(|| invalid("debug thread inventory must contain 1 to 64 rows"))?;
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.get("id").and_then(Value::as_i64).filter(|&id| id > 0);
        if !row.get("name").is_some_and(Value::is_string) {
            return Err(invalid("malformed debug thread entry"));
        }
        ids.push(id.ok_or_else(|| invalid("invalid debug thread ID"))?);
    }
    ids.sort_unstable();
    if ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("duplicate debug thread ID"));
    }
    if ids.binary_search(&pause.stopped_thread_id).is_err() {
        return Err(invalid("debug thread inventory omitted the stopped thread"));
    }
    Ok(PausedThreads {
        generation: pause.generation,
        stopped_thread_id: pause.stopped_thread_id,
        all_threads_stopped: pause.all_threads_stopped,
        thread_ids: ids,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pause() -> Pause {
        Pause {
            generation: 3,
            stopped_thread_id: 7,
            all_threads_stopped: None,
        }
    }

    #[test]
    fn copies_only_ids_and_never_guesses_all_threads_stopped() {
        let metadata = project(&json!({"threads":[{"id":9,"name":"unshared label"},{"id":7,"name":"unshared marker","value":"unshared body"}]}), pause()).unwrap();
        assert_eq!(
            metadata,
            PausedThreads {
                generation: 3,
                stopped_thread_id: 7,
                all_threads_stopped: None,
                thread_ids: vec![7, 9]
            }
        );
        assert!(!format!("{metadata:?}").contains("unshared"));
    }

    #[test]
    fn rejects_empty_duplicate_oversized_invalid_and_missing_stopped_id() {
        for rows in [
            json!([]),
            json!([{"id":7,"name":"x"},{"id":7,"name":"y"}]),
            json!([{"id":8,"name":"x"}]),
            json!([{"id":-1,"name":"x"}]),
            json!([{"id":"7","name":"x"}]),
            json!([{"id":7,"name":false}]),
            json!((1..=65)
                .map(|id| json!({"id":id,"name":"x"}))
                .collect::<Vec<_>>()),
        ] {
            assert_eq!(
                project(&json!({"threads":rows}), pause())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            project(&json!({"threads":null}), pause())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
