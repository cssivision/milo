use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::PathBuf,
};

use anyhow::{Context, Result};
use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAX_TODOS: usize = 256;
const MAX_CONTENT_CHARS: usize = 4_000;

#[derive(Clone)]
pub struct TodoListTool {
    root: PathBuf,
    session_key: String,
    scope: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct TodoItem {
    id: String,
    content: String,
    status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "parentId")]
    parent_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl<'de> Deserialize<'de> for TodoStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            _ => Self::Pending,
        })
    }
}

#[derive(Debug)]
pub struct TodoListArgs {
    todos: TodoInput,
    merge: bool,
}

#[derive(Debug)]
enum TodoInput {
    Read,
    Replace(Vec<TodoItem>),
}

impl<'de> Deserialize<'de> for TodoListArgs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut object = Map::<String, Value>::deserialize(deserializer)?;
        let merge = object
            .remove("merge")
            .map(serde_json::from_value)
            .transpose()
            .map_err(serde::de::Error::custom)?
            .unwrap_or(false);
        let todos = match object.remove("todos") {
            None => TodoInput::Read,
            Some(Value::Array(todos)) => TodoInput::Replace(
                todos
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(serde::de::Error::custom)?,
            ),
            Some(_) => return Err(serde::de::Error::custom("todos must be an array")),
        };
        Ok(Self { todos, merge })
    }
}

impl TodoListTool {
    pub fn new(root: PathBuf, session_key: impl Into<String>, scope: PathBuf) -> Self {
        Self {
            root,
            session_key: session_key.into(),
            scope,
        }
    }

    fn path(&self) -> PathBuf {
        self.root
            .join(format!("{}.json", file_name(&self.session_key)))
    }

    fn load(&self) -> Result<Vec<TodoItem>> {
        let path = self.path();
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse todo list {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error).with_context(|| format!("read todo list {}", path.display())),
        }
    }

    fn save(&self, todos: &[TodoItem]) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("create todo directory {}", self.root.display()))?;
        let path = self.path();
        let temporary = self.root.join(format!(
            ".{}.{}.tmp",
            file_name(&self.session_key),
            Uuid::new_v4()
        ));
        let bytes = serde_json::to_vec_pretty(todos).context("serialize todo list")?;
        let result = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .with_context(|| format!("create temporary todo list {}", temporary.display()))?;
            file.write_all(&bytes)
                .with_context(|| format!("write temporary todo list {}", temporary.display()))?;
            file.sync_all()
                .with_context(|| format!("sync temporary todo list {}", temporary.display()))?;
            fs::rename(&temporary, &path).with_context(|| {
                format!(
                    "atomically replace todo list {} with {}",
                    path.display(),
                    temporary.display()
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

impl Tool for TodoListTool {
    const NAME: &'static str = "todo_list";
    type Args = TodoListArgs;
    type Output = Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Read or update the current session's task checklist. Call without todos to read it. \
         Otherwise replace it by default; set merge to true to update items by ID while \
         retaining the existing order and appending new items. Use pending, in_progress, \
         completed, or cancelled status."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The complete replacement or merge update. Omit to read the current list.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "content": { "type": "string", "maxLength": MAX_CONTENT_CHARS },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed", "cancelled"]
                            },
                            "parent_id": { "type": "string" }
                        },
                        "required": ["id", "content"],
                        "additionalProperties": false
                    },
                    "maxItems": MAX_TODOS
                },
                "merge": {
                    "type": "boolean",
                    "description": "When true, update matching IDs and append new IDs instead of replacing the list."
                }
            },
            "additionalProperties": false
        })
    }

    fn footprint(&self, _args: &Self::Args) -> Touches {
        Touches::Writes(Scope::Paths(vec![self.scope.clone()]))
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: TodoListArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        let current = self.load().map_err(to_tool_error)?;
        let todos = match args.todos {
            TodoInput::Read => normalize(current).map_err(ToolExecutionError::invalid_args)?,
            TodoInput::Replace(todos) if args.merge => {
                let todos = merge(current, todos).map_err(ToolExecutionError::invalid_args)?;
                self.save(&todos).map_err(to_tool_error)?;
                todos
            }
            TodoInput::Replace(todos) => {
                let todos = normalize(todos).map_err(ToolExecutionError::invalid_args)?;
                self.save(&todos).map_err(to_tool_error)?;
                todos
            }
        };
        Ok(snapshot(&todos))
    }
}

fn to_tool_error(error: anyhow::Error) -> ToolExecutionError {
    ToolExecutionError::other(error.to_string())
}

fn merge(current: Vec<TodoItem>, updates: Vec<TodoItem>) -> Result<Vec<TodoItem>, String> {
    let mut todos = normalize(current)?;
    let updates = normalize(updates)?;
    let index: HashMap<_, _> = todos
        .iter()
        .enumerate()
        .map(|(index, todo)| (todo.id.clone(), index))
        .collect();
    for update in updates {
        if let Some(index) = index.get(&update.id) {
            todos[*index] = update;
        } else {
            todos.push(update);
        }
    }
    normalize(todos)
}

fn normalize(todos: Vec<TodoItem>) -> Result<Vec<TodoItem>, String> {
    let mut last_by_id = HashMap::new();
    for (index, todo) in todos.iter().enumerate() {
        let id = todo.id.trim();
        if id.is_empty() {
            return Err("todo id cannot be empty".into());
        }
        if todo.content.trim().is_empty() {
            return Err(format!("todo {id:?} content cannot be empty"));
        }
        if todo.content.chars().count() > MAX_CONTENT_CHARS {
            return Err(format!(
                "todo {id:?} content exceeds {MAX_CONTENT_CHARS} characters"
            ));
        }
        last_by_id.insert(id.to_owned(), index);
    }
    let mut normalized = Vec::new();
    for (index, mut todo) in todos.into_iter().enumerate() {
        let id = todo.id.trim().to_owned();
        if last_by_id[&id] != index {
            continue;
        }
        todo.id = id;
        todo.content = todo.content.trim().to_owned();
        todo.parent_id = todo
            .parent_id
            .map(|parent| parent.trim().to_owned())
            .filter(|parent| !parent.is_empty());
        normalized.push(todo);
    }
    if normalized.len() > MAX_TODOS {
        return Err(format!(
            "todo list cannot contain more than {MAX_TODOS} items"
        ));
    }
    clear_invalid_parents(&mut normalized);
    Ok(normalized)
}

fn clear_invalid_parents(todos: &mut [TodoItem]) {
    let ids: HashSet<_> = todos.iter().map(|todo| todo.id.clone()).collect();
    for todo in todos.iter_mut() {
        if todo
            .parent_id
            .as_deref()
            .is_some_and(|parent| !ids.contains(parent))
        {
            todo.parent_id = None;
        }
    }
    let parents: HashMap<_, _> = todos
        .iter()
        .map(|todo| (todo.id.as_str(), todo.parent_id.as_deref()))
        .collect();
    let mut cyclic = HashSet::new();
    for todo in todos.iter() {
        let mut path = Vec::new();
        let mut positions = HashMap::new();
        let mut current = todo.id.as_str();
        while let Some(Some(parent)) = parents.get(current) {
            positions.insert(current, path.len());
            path.push(current);
            if let Some(start) = positions.get(parent) {
                cyclic.extend(path[*start..].iter().map(|id| (*id).to_owned()));
                break;
            }
            current = parent;
        }
    }
    for todo in todos {
        if cyclic.contains(&todo.id) {
            todo.parent_id = None;
        }
    }
}

fn snapshot(todos: &[TodoItem]) -> Value {
    let mut status_counts = Map::new();
    for status in ["pending", "in_progress", "completed", "cancelled"] {
        status_counts.insert(status.into(), json!(0));
    }
    for todo in todos {
        let status = match todo.status {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Completed => "completed",
            TodoStatus::Cancelled => "cancelled",
        };
        let count = status_counts
            .get_mut(status)
            .expect("all statuses are initialized");
        *count = json!(count.as_u64().unwrap() + 1);
    }
    json!({ "todos": todos, "summary": { "total": todos.len(), "by_status": status_counts } })
}

fn file_name(session_key: &str) -> String {
    Sha256::digest(session_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, content: &str, status: TodoStatus, parent_id: Option<&str>) -> TodoItem {
        TodoItem {
            id: id.into(),
            content: content.into(),
            status,
            parent_id: parent_id.map(str::to_owned),
        }
    }

    #[test]
    fn persists_each_session_in_a_distinct_hashed_file() {
        let root = std::env::temp_dir().join(format!("milo-todo-test-{}", Uuid::new_v4()));
        let first = TodoListTool::new(root.clone(), "http:alice:one", "/scope/one".into());
        let second = TodoListTool::new(root.clone(), "http:alice:two", "/scope/two".into());
        first
            .save(&[item("one", "first", TodoStatus::Pending, None)])
            .unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(first.load().unwrap().len(), 1);
        assert!(second.load().unwrap().is_empty());
        assert_eq!(
            TodoListTool::new(root.clone(), "http:alice:one", "/scope/one".into())
                .load()
                .unwrap()
                .len(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_save_keeps_the_previous_file_intact() {
        let root = std::env::temp_dir().join(format!("milo-todo-test-{}", Uuid::new_v4()));
        let tool = TodoListTool::new(root.clone(), "session", "/scope/session".into());
        fs::create_dir_all(&root).unwrap();
        fs::create_dir(tool.path()).unwrap();
        assert!(
            tool.save(&[item("new", "new", TodoStatus::Completed, None)])
                .is_err()
        );
        assert!(tool.path().is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn normalization_keeps_last_duplicate_and_clears_bad_parents() {
        let todos = normalize(vec![
            item("a", "old", TodoStatus::Pending, None),
            item("a", "new", TodoStatus::Completed, Some("missing")),
            item("b", "child", TodoStatus::Pending, Some("c")),
            item("c", "parent", TodoStatus::Pending, Some("b")),
        ])
        .unwrap();
        assert_eq!(todos[0].content, "new");
        assert_eq!(todos[0].parent_id, None);
        assert_eq!(todos[1].parent_id, None);
        assert_eq!(todos[2].parent_id, None);
    }

    #[test]
    fn merge_preserves_existing_order_and_appends_new_items() {
        let merged = merge(
            vec![
                item("one", "one", TodoStatus::Pending, None),
                item("two", "two", TodoStatus::Pending, None),
            ],
            vec![
                item("two", "updated", TodoStatus::Completed, None),
                item("three", "three", TodoStatus::Pending, None),
            ],
        )
        .unwrap();
        assert_eq!(
            merged.iter().map(|todo| &todo.id).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
        assert_eq!(merged[1].content, "updated");
    }

    #[test]
    fn missing_todos_reads_and_unknown_status_becomes_pending() {
        let read: TodoListArgs = serde_json::from_value(json!({ "merge": true })).unwrap();
        assert!(matches!(read.todos, TodoInput::Read));

        let write: TodoListArgs = serde_json::from_value(json!({
            "todos": [{ "id": "one", "content": "task", "status": "future_status" }]
        }))
        .unwrap();
        let TodoInput::Replace(todos) = write.todos else {
            panic!("todos should be a replacement");
        };
        assert_eq!(todos[0].status, TodoStatus::Pending);
    }

    #[test]
    fn snapshot_returns_full_list_and_status_summary() {
        let output = snapshot(&[
            item("one", "first", TodoStatus::Pending, None),
            item("two", "second", TodoStatus::Completed, None),
        ]);
        assert_eq!(output["todos"][0]["id"], "one");
        assert_eq!(output["summary"]["total"], 2);
        assert_eq!(output["summary"]["by_status"]["pending"], 1);
        assert_eq!(output["summary"]["by_status"]["completed"], 1);
    }
}
