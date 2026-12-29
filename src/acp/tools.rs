use anyhow::{Context, Result, bail};
use serde_json::{Value as JsonValue, json};
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Result of executing a built-in coding tool, including structured metadata
/// for ACP `tool_call` UI updates (e.g., diffs and bash output in Desk420).
#[derive(Debug, Clone)]
pub struct ToolExecResult {
    /// Text returned back to the LLM as the tool response.
    pub output: String,
    /// Whether the tool succeeded.
    pub ok: bool,
    /// ACP tool kind: "read", "edit", "execute", "search", "other".
    pub kind: &'static str,
    /// Optional ACP diff content for Desk420's inline diff & Changes UI.
    pub diff: Option<ToolDiff>,
    /// Optional bash exit code.
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct ToolDiff {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

/// OpenAI-format tool definitions sent to the Hugind server.
pub fn openai_tool_definitions() -> Vec<JsonValue> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file's contents with line numbers. Use start_line and end_line for large files.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path (relative to project cwd or absolute)" },
                        "start_line": { "type": "integer", "description": "1-indexed first line to read (optional)" },
                        "end_line": { "type": "integer", "description": "1-indexed last line to read inclusive (optional)" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Surgically edit a file by replacing an exact substring old_string with new_string.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path relative to project cwd" },
                        "old_string": { "type": "string", "description": "Exact existing text to replace" },
                        "new_string": { "type": "string", "description": "Replacement text" }
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Create or overwrite a file with the given content. Creates parent directories automatically.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path relative to project cwd" },
                        "content": { "type": "string", "description": "Full file content" }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "List files and directories inside a directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Directory path (defaults to '.')" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "grep",
                "description": "Search for a text pattern recursively across project files.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Substring to search for (case-insensitive)" },
                        "path": { "type": "string", "description": "Subdirectory or file to search (defaults to '.')" }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "bash",
                "description": "Execute a shell command in the project working directory (e.g. npm run build, git status, tests).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute via sh -c" },
                        "timeout_secs": { "type": "integer", "description": "Optional timeout in seconds (default 60)" }
                    },
                    "required": ["command"]
                }
            }
        }),
    ]
}

/// Map a tool name to its ACP `kind`.
pub fn tool_kind(name: &str) -> &'static str {
    match name {
        "read_file" | "list_dir" => "read",
        "edit_file" | "write_file" => "edit",
        "grep" => "search",
        "bash" => "execute",
        _ => "other",
    }
}

/// Build a concise human-readable title for ACP `tool_call` cards.
pub fn tool_title(name: &str, args: &JsonValue) -> String {
    match name {
        "read_file" => format!("Read `{}`", args.get("path").and_then(|v| v.as_str()).unwrap_or("?")),
        "edit_file" => format!("Edit `{}`", args.get("path").and_then(|v| v.as_str()).unwrap_or("?")),
        "write_file" => format!("Write `{}`", args.get("path").and_then(|v| v.as_str()).unwrap_or("?")),
        "list_dir" => format!("List `{}`", args.get("path").and_then(|v| v.as_str()).unwrap_or(".")),
        "grep" => format!("Search `{}`", args.get("pattern").and_then(|v| v.as_str()).unwrap_or("")),
        "bash" => format!("Execute `{}`", args.get("command").and_then(|v| v.as_str()).unwrap_or("")),
        other => other.to_string(),
    }
}

/// Whether this tool requires user permission via ACP `session/request_permission`.
pub fn requires_permission(name: &str) -> bool {
    matches!(name, "bash")
}

/// Execute a built-in coding tool rooted at `cwd`.
pub async fn execute_tool(name: &str, args: &JsonValue, cwd: &Path) -> ToolExecResult {
    match name {
        "read_file" => exec_read_file(args, cwd),
        "edit_file" => exec_edit_file(args, cwd),
        "write_file" => exec_write_file(args, cwd),
        "list_dir" => exec_list_dir(args, cwd),
        "grep" => exec_grep(args, cwd),
        "bash" => exec_bash(args, cwd).await,
        other => ToolExecResult {
            output: format!("Error: unknown tool '{}'", other),
            ok: false,
            kind: "other",
            diff: None,
            exit_code: None,
        },
    }
}

fn resolve_path_in_cwd(raw: &str, cwd: &Path) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("path cannot be empty");
    }
    let p = Path::new(trimmed);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    Ok(candidate)
}

fn exec_read_file(args: &JsonValue, cwd: &Path) -> ToolExecResult {
    let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let start_line = args
        .get("start_line")
        .and_then(|v| v.as_u64())
        .map(|n| n.max(1) as usize);
    let end_line = args
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let result: Result<String> = (|| {
        let path = resolve_path_in_cwd(path_str, cwd)?;
        let content = fs::read_to_string(&path)
            .with_context(|| format!("failed to read '{}'", path.display()))?;
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let from = start_line.unwrap_or(1).saturating_sub(1).min(total);
        let to = end_line.unwrap_or(from + 250).min(total);

        let mut out = String::new();
        for (idx, line) in lines[from..to].iter().enumerate() {
            out.push_str(&format!("{:>4} | {}\n", from + idx + 1, line));
            if out.len() > 24_000 {
                out.push_str(&format!(
                    "... [truncated at line {} of {}; use start_line/end_line to read more]\n",
                    from + idx + 1,
                    total
                ));
                break;
            }
        }
        if to < total && out.len() <= 24_000 {
            out.push_str(&format!(
                "... [showing lines {}-{} of {}; use start_line/end_line to read more]\n",
                from + 1,
                to,
                total
            ));
        }
        Ok(out)
    })();

    match result {
        Ok(output) => ToolExecResult {
            output,
            ok: true,
            kind: "read",
            diff: None,
            exit_code: None,
        },
        Err(e) => ToolExecResult {
            output: format!("Error: {}", e),
            ok: false,
            kind: "read",
            diff: None,
            exit_code: None,
        },
    }
}

fn exec_edit_file(args: &JsonValue, cwd: &Path) -> ToolExecResult {
    let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let old_str = args.get("old_string").and_then(|v| v.as_str()).unwrap_or("");
    let new_str = args.get("new_string").and_then(|v| v.as_str()).unwrap_or("");

    let result: Result<(String, ToolDiff)> = (|| {
        if old_str.is_empty() {
            bail!("old_string cannot be empty (use write_file for new files)");
        }
        let path = resolve_path_in_cwd(path_str, cwd)?;
        let content = fs::read_to_string(&path)
            .with_context(|| format!("failed to read '{}'", path.display()))?;

        let count = content.matches(old_str).count();
        if count == 0 {
            bail!(
                "old_string not found in '{}'. Read the file first to verify exact text.",
                path.display()
            );
        }
        if count > 1 {
            bail!(
                "old_string matched {} times in '{}'. Include more surrounding context so the match is unique.",
                count,
                path.display()
            );
        }

        let updated = content.replacen(old_str, new_str, 1);
        fs::write(&path, &updated)
            .with_context(|| format!("failed to write '{}'", path.display()))?;

        let diff = ToolDiff {
            path: path.to_string_lossy().into_owned(),
            old_text: old_str.to_string(),
            new_text: new_str.to_string(),
        };
        Ok((format!("Updated '{}'", path.display()), diff))
    })();

    match result {
        Ok((output, diff)) => ToolExecResult {
            output,
            ok: true,
            kind: "edit",
            diff: Some(diff),
            exit_code: None,
        },
        Err(e) => ToolExecResult {
            output: format!("Error: {}", e),
            ok: false,
            kind: "edit",
            diff: None,
            exit_code: None,
        },
    }
}

fn exec_write_file(args: &JsonValue, cwd: &Path) -> ToolExecResult {
    let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");

    let result: Result<(String, ToolDiff)> = (|| {
        let path = resolve_path_in_cwd(path_str, cwd)?;
        let old_text = fs::read_to_string(&path).unwrap_or_default();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create dir '{}'", parent.display()))?;
            }
        }
        fs::write(&path, content)
            .with_context(|| format!("failed to write '{}'", path.display()))?;

        let diff = ToolDiff {
            path: path.to_string_lossy().into_owned(),
            old_text,
            new_text: content.to_string(),
        };
        Ok((
            format!("Wrote {} bytes to '{}'", content.len(), path.display()),
            diff,
        ))
    })();

    match result {
        Ok((output, diff)) => ToolExecResult {
            output,
            ok: true,
            kind: "edit",
            diff: Some(diff),
            exit_code: None,
        },
        Err(e) => ToolExecResult {
            output: format!("Error: {}", e),
            ok: false,
            kind: "edit",
            diff: None,
            exit_code: None,
        },
    }
}

fn exec_list_dir(args: &JsonValue, cwd: &Path) -> ToolExecResult {
    let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
    let result: Result<String> = (|| {
        let path = resolve_path_in_cwd(path_str, cwd)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&path)
            .with_context(|| format!("failed to read dir '{}'", path.display()))?
        {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), ".git" | "node_modules" | "target" | ".DS_Store") {
                continue;
            }
            let suffix = if entry.file_type()?.is_dir() { "/" } else { "" };
            entries.push(format!("{}{}", name, suffix));
        }
        entries.sort();
        Ok(entries.join("\n"))
    })();

    match result {
        Ok(output) => ToolExecResult {
            output,
            ok: true,
            kind: "read",
            diff: None,
            exit_code: None,
        },
        Err(e) => ToolExecResult {
            output: format!("Error: {}", e),
            ok: false,
            kind: "read",
            diff: None,
            exit_code: None,
        },
    }
}

fn exec_grep(args: &JsonValue, cwd: &Path) -> ToolExecResult {
    let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
    let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");

    let result: Result<String> = (|| {
        if pattern.is_empty() {
            bail!("pattern cannot be empty");
        }
        let root = resolve_path_in_cwd(path_str, cwd)?;
        let needle = pattern.to_lowercase();
        let mut matches = Vec::new();
        let mut stack = vec![root];

        while let Some(dir) = stack.pop() {
            if matches.len() >= 50 {
                break;
            }
            if dir.is_file() {
                grep_file(&dir, cwd, &needle, &mut matches);
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if matches!(
                    name.as_str(),
                    ".git" | "node_modules" | "target" | "dist" | "build" | ".next"
                ) {
                    continue;
                }
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    grep_file(&p, cwd, &needle, &mut matches);
                    if matches.len() >= 50 {
                        break;
                    }
                }
            }
        }

        if matches.is_empty() {
            Ok("No matches found.".to_string())
        } else {
            Ok(matches.join("\n"))
        }
    })();

    match result {
        Ok(output) => ToolExecResult {
            output,
            ok: true,
            kind: "search",
            diff: None,
            exit_code: None,
        },
        Err(e) => ToolExecResult {
            output: format!("Error: {}", e),
            ok: false,
            kind: "search",
            diff: None,
            exit_code: None,
        },
    }
}

fn grep_file(path: &Path, cwd: &Path, needle_lower: &str, out: &mut Vec<String>) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() > 512 * 1024 {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let rel = path.strip_prefix(cwd).unwrap_or(path).display();
    for (idx, line) in content.lines().enumerate() {
        if line.to_lowercase().contains(needle_lower) {
            let trimmed = crate::core::runtime::util::truncate_utf8_prefix(line.trim(), 160);
            out.push(format!("{}:{}: {}", rel, idx + 1, trimmed));
            if out.len() >= 50 {
                break;
            }
        }
    }
}

async fn exec_bash(args: &JsonValue, cwd: &Path) -> ToolExecResult {
    let cmd_str = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(60)
        .min(300);

    if cmd_str.trim().is_empty() {
        return ToolExecResult {
            output: "Error: command cannot be empty".to_string(),
            ok: false,
            kind: "execute",
            diff: None,
            exit_code: Some(1),
        };
    }

    let mut command = Command::new("sh");
    command.arg("-c").arg(cmd_str);
    if cwd.exists() {
        command.current_dir(cwd);
    }
    command.kill_on_drop(true);

    let fut = command.output();
    match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), fut).await {
        Ok(Ok(output)) => {
            let code = output.status.code().unwrap_or(-1);
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            const MAX_OUT: usize = 16_000;
            if combined.len() > MAX_OUT {
                combined = format!(
                    "{}\n...[truncated, {} bytes total]",
                    crate::core::runtime::util::truncate_utf8_prefix(&combined, MAX_OUT),
                    combined.len()
                );
            }
            if combined.trim().is_empty() {
                combined = format!("(exit code {})", code);
            }
            ToolExecResult {
                output: combined,
                ok: output.status.success(),
                kind: "execute",
                diff: None,
                exit_code: Some(code),
            }
        }
        Ok(Err(e)) => ToolExecResult {
            output: format!("Error spawning command: {}", e),
            ok: false,
            kind: "execute",
            diff: None,
            exit_code: Some(1),
        },
        Err(_) => ToolExecResult {
            output: format!("Error: command timed out after {}s", timeout_secs),
            ok: false,
            kind: "execute",
            diff: None,
            exit_code: Some(124),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_read_and_edit_file_produce_diff() {
        let dir = tempdir().unwrap();
        let w = exec_write_file(&json!({"path": "src/app.js", "content": "const x = 1;\nconst y = 2;\n"}), dir.path());
        assert!(w.ok);
        assert!(w.diff.is_some());

        let r = exec_read_file(&json!({"path": "src/app.js"}), dir.path());
        assert!(r.ok);
        assert!(r.output.contains("1 | const x = 1;"));

        let e = exec_edit_file(&json!({
            "path": "src/app.js",
            "old_string": "const x = 1;",
            "new_string": "const x = 42;"
        }), dir.path());
        assert!(e.ok);
        let diff = e.diff.expect("diff");
        assert_eq!(diff.old_text, "const x = 1;");
        assert_eq!(diff.new_text, "const x = 42;");

        let g = exec_grep(&json!({"pattern": "42"}), dir.path());
        assert!(g.ok);
        assert!(g.output.contains("src/app.js:1"));
    }
}
