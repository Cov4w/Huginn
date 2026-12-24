use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: &str = "project-tcrs-main";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub project_id: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
struct Scope {
    #[serde(rename = "type")]
    kind: String,
    path: String,
}

#[derive(Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Start {
    project_id: Option<String>,
    idempotency_key: String,
    feature_key: String,
    feature_title: String,
    scope: Vec<Scope>,
    agent_client: String,
}

fn valid_path(path: &str) -> bool {
    path.len() <= 256
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

// shortcut: single-project PATH reservations live until restart, replace with PostgreSQL in Phase 1.
pub struct Board {
    epoch: Uuid,
    tasks: Vec<(Start, Value)>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            epoch: Uuid::new_v4(),
            tasks: Vec::new(),
        }
    }
}

impl Board {
    pub fn context(&self, query: Query) -> Result<Value, &'static str> {
        if query.project_id.as_deref().unwrap_or(PROJECT) != PROJECT {
            return Err("FORBIDDEN_PROJECT");
        }
        let active: Vec<_> = self
            .tasks
            .iter()
            .map(|(task, receipt)| {
                json!({
                    "task_id": receipt["task_id"], "status": "IN_PROGRESS",
                    "feature_key": task.feature_key, "feature_title": task.feature_title,
                    "scope": task.scope, "agent_client": task.agent_client
                })
            })
            .collect();
        Ok(
            json!({"project_id": PROJECT, "server_epoch": self.epoch.to_string(),
            "context_version": active.len(), "active_tasks": active, "completed_tasks": []}),
        )
    }

    pub fn start(&mut self, mut task: Start) -> Result<Value, &'static str> {
        if task.project_id.take().as_deref().unwrap_or(PROJECT) != PROJECT {
            return Err("FORBIDDEN_PROJECT");
        }
        if !(8..=128).contains(&task.idempotency_key.len())
            || task.feature_key.len() > 64
            || !task.feature_key.split('-').all(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
            || task.feature_title.trim().is_empty()
            || task.feature_title.chars().count() > 120
            || task.agent_client.trim().is_empty()
            || task.agent_client.len() > 64
            || !(1..=30).contains(&task.scope.len())
        {
            return Err("INVALID_INPUT");
        }
        if task
            .scope
            .iter()
            .any(|s| s.kind != "PATH" || !valid_path(&s.path))
        {
            return Err("INVALID_SCOPE_PATH");
        }
        for (old, receipt) in &self.tasks {
            if old.idempotency_key == task.idempotency_key {
                return if old == &task {
                    Ok(receipt.clone())
                } else {
                    Err("IDEMPOTENCY_KEY_CONFLICT")
                };
            }
        }
        for (old, _) in &self.tasks {
            if old.feature_key == task.feature_key {
                return Err("FEATURE_ALREADY_ACTIVE");
            }
            for a in &old.scope {
                for b in &task.scope {
                    let left = std::path::Path::new(&a.path);
                    let right = std::path::Path::new(&b.path);
                    if left.starts_with(right) || right.starts_with(left) {
                        return Err("SCOPE_OVERLAP");
                    }
                }
            }
        }
        if self.tasks.len() >= 100 {
            return Err("ACTIVE_TASK_LIMIT_EXCEEDED");
        }
        let n = self.tasks.len() + 1;
        let receipt = json!({"task_id": format!("TASK-{n:04}"), "task_version": 1,
            "status": "IN_PROGRESS", "server_epoch": self.epoch.to_string(),
            "context_version": n, "started_at": Utc::now().to_rfc3339(), "warnings": []});
        self.tasks.push((task, receipt.clone()));
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(key: &str, path: &str) -> Start {
        serde_json::from_value(json!({"idempotency_key":format!("request-{key}"),
            "feature_key":key,"feature_title":"Login","agent_client":"codex",
            "scope":[{"type":"PATH","path":path}]}))
        .unwrap()
    }

    #[test]
    fn replay_and_overlap() {
        let mut board = Board::default();
        let first = board.start(task("login", "src/auth")).unwrap();
        assert_eq!(board.start(task("login", "src/auth")).unwrap(), first);
        assert_eq!(
            board.start(task("login", "other")),
            Err("IDEMPOTENCY_KEY_CONFLICT")
        );
        for path in ["src", "src/auth", "src/auth/lib.rs"] {
            assert_eq!(board.start(task("other", path)), Err("SCOPE_OVERLAP"));
        }
        assert_eq!(
            board.start(task("other", "src/author")).unwrap()["context_version"],
            2
        );
        let context = board.context(Query { project_id: None }).unwrap();
        assert_eq!(context["active_tasks"].as_array().unwrap().len(), 2);
        assert!(!context.to_string().contains("request-login"));
    }

    #[test]
    fn invalid_requests_do_not_reserve() {
        let mut board = Board::default();
        for path in ["", ".", "/root", "src/../file", "src//file", "a\\b", "a/"] {
            assert_eq!(board.start(task("login", path)), Err("INVALID_SCOPE_PATH"));
        }
        assert_eq!(board.start(task("bad--key", "src")), Err("INVALID_INPUT"));
        let mut other = task("login", "src");
        other.project_id = Some("other".into());
        assert_eq!(board.start(other), Err("FORBIDDEN_PROJECT"));
        assert!(board.tasks.is_empty());
    }
}
